//! Work items: the features a session is working on, for the app's Work strip.
//!
//! styrd creates one when a session starts a helper (titled from the brief's GOAL
//! line or first line) and adds later helpers to it when their brief names the same
//! title or they work in the same worktree. A read-only reviewer of an item's
//! worktree or commit moves it to `review`; a new writing helper on an item past
//! writing moves it to `fixing`. Nothing else is guessed: when the helpers stop,
//! the item says so (`helpers_finished`) and stays where it is until the agent
//! marks it with `styr work set`. See docs/guide.md, "Work strip".

use super::{BusMsg, Daemon, Inner, caller::LocalCaller};
use anyhow::{Context, Result, bail, ensure};
use std::path::PathBuf;
use styr_core::SessionStatus;
use styr_core::checks::ChecksBrief;
use styr_core::event::now_ms;
use styr_core::ids::SessionId;
use styr_core::ipc::Response;
use styr_core::night::NightState;
use styr_core::work::{
    self, WorkAction, WorkCounts, WorkDerived, WorkEntry, WorkGroup, WorkItem, WorkLatest,
    WorkOverview, WorkStage,
};

/// Longest title or note an agent can set (notes are one line).
const TITLE_MAX: usize = 120;
const NOTE_MAX: usize = 200;
/// A title written into a brief this long or longer counts as naming that item.
const NAMED_TITLE_MIN: usize = 16;
const HOUR_MS: i64 = 60 * 60 * 1000;
/// Phones hide dropped items at once and installed ones after local midnight;
/// styrd stops sending them a while later, so the list doesn't grow for ever.
const PHONE_KEEPS_DROPPED_MS: i64 = 24 * HOUR_MS;
const PHONE_KEEPS_INSTALLED_MS: i64 = 48 * HOUR_MS;
/// The Work list across sessions: at most this many rows.
const OVERVIEW_MAX: usize = 40;
/// Finished things (installed items, job and night runs) stay this long.
const RECENT_MS: i64 = 24 * HOUR_MS;
/// An open item nobody touched for this long leaves the list (not its strip).
const STALE_MS: i64 = 72 * HOUR_MS;

/// Ordered, counted and bounded (see `WorkOverview`).
pub(crate) fn overview_of(mut entries: Vec<WorkEntry>) -> WorkOverview {
    let mut counts = WorkCounts::default();
    for entry in &entries {
        match entry.group() {
            WorkGroup::NeedsYou => counts.needs_you += 1,
            WorkGroup::Active => counts.active += 1,
            WorkGroup::Recent => {}
        }
        let ready = match entry {
            WorkEntry::Feature { item, .. } => item.shown_stage() == WorkStage::Ready,
            WorkEntry::Night { state, group, .. } => {
                *group == WorkGroup::Recent && state == NightState::Reported.as_str()
            }
            WorkEntry::Job { .. } => false,
        };
        counts.ready += u32::from(ready);
    }
    entries.sort_by(|a, b| a.group().cmp(&b.group()).then(b.at_ms().cmp(&a.at_ms())));
    let more = entries.len().saturating_sub(OVERVIEW_MAX) as u32;
    entries.truncate(OVERVIEW_MAX);
    WorkOverview {
        counts,
        entries,
        more,
    }
}

fn one_line(text: &str, max: usize) -> Option<String> {
    let line = work::shorten(text, max);
    (!line.is_empty()).then_some(line)
}

fn new_id() -> String {
    ulid::Ulid::generate().to_string().to_lowercase()
}

/// Every helper has stopped: its session ended, or its turn ended after it said
/// something (a helper that hasn't started yet also waits, with nothing said).
fn helpers_finished(g: &Inner, helpers: &[SessionId]) -> bool {
    !helpers.is_empty()
        && helpers.iter().all(|h| {
            g.trackers.get(h).is_some_and(|t| match t.status() {
                SessionStatus::Done => true,
                SessionStatus::Waiting | SessionStatus::Error => t.activity().is_some(),
                SessionStatus::Working | SessionStatus::NeedsApproval => false,
            })
        })
}

/// Fill in what styrd reads live: finished or asking helpers, and the latest checks
/// run of a helper's session or of its own worktree (not the lead's folder, which
/// every item shares). Never touches the stage.
fn derive(g: &Inner, item: &mut WorkItem) {
    let cwd = |id: &SessionId| g.store.session(id).ok().flatten().and_then(|r| r.cwd);
    let lead_cwd = cwd(&item.session);
    let asking = item
        .helpers
        .iter()
        .find(|h| {
            g.trackers
                .get(*h)
                .is_some_and(|t| t.status() == SessionStatus::NeedsApproval)
        })
        .cloned();
    let mut checks: Option<ChecksBrief> = None;
    for helper in &item.helpers {
        let own = g.store.latest_checks_of_session(helper).ok().flatten();
        let tree = cwd(helper)
            .filter(|tree| Some(tree) != lead_cwd.as_ref())
            .and_then(|tree| g.store.latest_checks_of_root(&tree).ok().flatten())
            .map(|stored| stored.run.brief);
        for run in own.into_iter().chain(tree) {
            if checks
                .as_ref()
                .is_none_or(|best| run.started_ms > best.started_ms)
            {
                checks = Some(run);
            }
        }
    }
    // The newest of: a helper's status line, the note, a checks run.
    let mut latest: Option<WorkLatest> = item.note.clone().map(|text| WorkLatest {
        text,
        at_ms: item.updated_ms,
    });
    let mut consider = |text: String, at_ms: i64| {
        if latest.as_ref().is_none_or(|l| at_ms > l.at_ms) {
            latest = Some(WorkLatest { text, at_ms });
        }
    };
    for helper in &item.helpers {
        let (Some(record), Some(activity)) = (
            g.store.session(helper).ok().flatten(),
            g.trackers.get(helper).and_then(|t| t.activity()),
        ) else {
            continue;
        };
        let agent = super::usage_queue::label(record.native.agent);
        consider(format!("{agent}: {activity}"), record.updated_ms);
    }
    if let Some(run) = &checks {
        let finished = run.started_ms + run.duration_ms.unwrap_or(0) as i64;
        consider(format!("Checks: {}", run.summary), finished);
    }
    item.derived = WorkDerived {
        helpers_finished: helpers_finished(g, &item.helpers),
        asking,
        checks,
        steps: g.store.work_steps(&item.id).unwrap_or_default(),
        latest,
    };
}

/// `wanted` among `items`: an id, a number from `styr work list` (1 = oldest), a
/// title, or a unique start of an id or part of a title.
fn find<'a>(items: &'a [WorkItem], wanted: &str) -> Result<&'a WorkItem> {
    let wanted = wanted.trim();
    ensure!(!wanted.is_empty(), "name the item: its id, number or title");
    if let Some(item) = items.iter().find(|i| i.id == wanted) {
        return Ok(item);
    }
    if let Ok(n) = wanted.parse::<usize>()
        && n >= 1
        && let Some(item) = items.get(n - 1)
    {
        return Ok(item);
    }
    if let Some(item) = items.iter().find(|i| i.title.eq_ignore_ascii_case(wanted)) {
        return Ok(item);
    }
    let lower = wanted.to_lowercase();
    let hits: Vec<_> = items
        .iter()
        .filter(|i| {
            (wanted.len() >= 4 && i.id.starts_with(&lower))
                || i.title.to_lowercase().contains(&lower)
        })
        .collect();
    match hits.as_slice() {
        [one] => Ok(one),
        [] => bail!("no work item {wanted:?} in this session (see `styr work list`)"),
        _ => bail!(
            "{wanted:?} matches {} work items; use the id or number from `styr work list`",
            hits.len()
        ),
    }
}

impl Daemon {
    /// A session's work items, oldest first, with their live part filled in.
    pub(crate) fn work_items(&self, session: &SessionId) -> Result<Vec<WorkItem>> {
        let g = self.lock();
        let mut items = g.store.work_items(session)?;
        for item in &mut items {
            derive(&g, item);
        }
        Ok(items)
    }

    /// What phones get: long-closed items left out (the app hides closed ones itself).
    pub(crate) fn phone_work_items(&self, session: &SessionId) -> Result<Vec<WorkItem>> {
        let now = now_ms();
        Ok(self
            .work_items(session)?
            .into_iter()
            .filter(|i| match i.stage {
                WorkStage::Dropped => now - i.updated_ms < PHONE_KEEPS_DROPPED_MS,
                WorkStage::Installed => now - i.updated_ms < PHONE_KEEPS_INSTALLED_MS,
                _ => true,
            })
            .collect())
    }

    /// Feature rows across every session `device` may read.
    pub(crate) fn work_feature_entries(&self, device: &str) -> Result<Vec<WorkEntry>> {
        let now = now_ms();
        let items: Vec<(WorkItem, Option<String>)> = {
            let g = self.lock();
            let mut out = vec![];
            for mut item in g.store.all_work_items()? {
                // Items of sessions this styrd forgot go with them.
                let Some(record) = g.store.session(&item.session)? else {
                    continue;
                };
                derive(&g, &mut item);
                let repo = record
                    .cwd
                    .as_deref()
                    .and_then(|c| c.file_name())
                    .map(|n| n.to_string_lossy().into_owned());
                out.push((item, repo));
            }
            out
        };
        Ok(items
            .into_iter()
            .filter_map(|(item, repo)| {
                let touched = item
                    .derived
                    .latest
                    .as_ref()
                    .map_or(item.updated_ms, |l| l.at_ms.max(item.updated_ms));
                let group = match item.shown_stage() {
                    WorkStage::Dropped => return None,
                    WorkStage::NeedsYou => WorkGroup::NeedsYou,
                    WorkStage::Installed if now - item.updated_ms < RECENT_MS => WorkGroup::Recent,
                    WorkStage::Installed => return None,
                    _ if now - touched > STALE_MS => return None,
                    WorkStage::Ready => WorkGroup::Recent,
                    _ => WorkGroup::Active,
                };
                Some((item, repo, group))
            })
            .filter(|(item, _, _)| {
                self.check(device, crate::api::Need::Read, Some(&item.session))
                    .is_ok()
            })
            .map(|(item, repo, group)| WorkEntry::Feature { group, item, repo })
            .collect())
    }

    /// Job runs running, waiting for review, or finished today, as `person` may
    /// see them in Jobs.
    pub(crate) fn work_job_entries(
        &self,
        person: Option<&crate::policy::Person>,
    ) -> Vec<WorkEntry> {
        let Ok(styr_core::phone::ServerMsg::Jobs { runs, .. }) = self.jobs_message(None, person)
        else {
            return vec![];
        };
        let now = now_ms();
        runs.into_iter()
            .filter_map(|run| {
                use styr_core::jobs::JobOutcome;
                let at = run.finished_ms.unwrap_or(run.started_ms);
                let (group, waiting) = match run.outcome {
                    JobOutcome::Running | JobOutcome::Queued => match &run.waiting {
                        Some(w) => (WorkGroup::NeedsYou, Some(w.clone())),
                        None => (WorkGroup::Active, None),
                    },
                    _ if run.waiting() => {
                        (WorkGroup::NeedsYou, Some("Waiting for your review".into()))
                    }
                    _ if now - at < RECENT_MS => (WorkGroup::Recent, None),
                    _ => return None,
                };
                Some(WorkEntry::Job {
                    group,
                    run: run.id,
                    repo: run.repo,
                    repo_name: run.repo_name,
                    job: run.job,
                    outcome: run.outcome.as_str().into(),
                    waiting,
                    summary: run.summary,
                    at_ms: at,
                })
            })
            .collect()
    }

    /// Night runs under way, or finished today.
    pub(crate) fn work_night_entries(&self) -> Vec<WorkEntry> {
        let now = now_ms();
        let Ok(nights) = self.night_list(None) else {
            return vec![];
        };
        nights
            .into_iter()
            .filter_map(|n| {
                let at = n.finished_ms.or(n.started_ms).or(n.locked_ms).unwrap_or(0);
                let group = match n.state {
                    NightState::Planned => return None,
                    NightState::Locked
                    | NightState::Building
                    | NightState::Frozen
                    | NightState::Evaluating
                    | NightState::Analysing => WorkGroup::Active,
                    NightState::Reported | NightState::Stopped | NightState::Failed
                        if now - at < RECENT_MS =>
                    {
                        WorkGroup::Recent
                    }
                    _ => return None,
                };
                Some(WorkEntry::Night {
                    group,
                    id: n.id,
                    title: n.title,
                    state: n.state.as_str().into(),
                    folder: n.folder,
                    error: n.error,
                    at_ms: at,
                })
            })
            .collect()
    }

    fn work_changed(&self, session: &SessionId) {
        let _ = self.bus.send(BusMsg::WorkItemsChanged(session.clone()));
    }

    /// `parent` started `helper` with `brief`: file it under one of the parent's
    /// work items (a new one, or the one it continues). Never fails the start.
    pub(crate) fn note_helper_work(
        &self,
        parent: &SessionId,
        helper: &SessionId,
        brief: Option<&str>,
        read_only: bool,
    ) {
        match self.file_helper_work(parent, helper, brief, read_only) {
            Ok(Some(owner)) => self.work_changed(&owner),
            Ok(None) => {}
            Err(error) => tracing::warn!(%error, %helper, "couldn't record the helper's work item"),
        }
    }

    fn file_helper_work(
        &self,
        parent: &SessionId,
        helper: &SessionId,
        brief: Option<&str>,
        read_only: bool,
    ) -> Result<Option<SessionId>> {
        let parent = self.fresh_successor(parent);
        if &parent == helper {
            return Ok(None);
        }
        let now = now_ms();
        let g = self.lock();
        let cwd_of = |id: &SessionId| -> Option<PathBuf> {
            let cwd = g.store.session(id).ok().flatten().and_then(|r| r.cwd)?;
            Some(std::fs::canonicalize(&cwd).unwrap_or(cwd))
        };
        let mut items = g.store.work_items(&parent)?;
        if items.iter().any(|i| i.helpers.contains(helper)) {
            return Ok(None);
        }
        // Only a checkout of its own says which item a helper is on: helpers in the
        // lead's own folder share it with everything else.
        let parent_cwd = cwd_of(&parent);
        let own_tree = cwd_of(helper).filter(|cwd| Some(cwd) != parent_cwd.as_ref());
        let same_tree = |item: &WorkItem| {
            own_tree.as_ref().is_some_and(|tree| {
                item.helpers
                    .iter()
                    .any(|h| cwd_of(h).as_ref() == Some(tree))
            })
        };
        let brief = brief.unwrap_or_default();
        let index = if read_only {
            // A reviewer: of an item's worktree or of its commit. Anything else
            // (a question, another review) isn't work of its own.
            let names_commit = |item: &WorkItem| {
                item.commit
                    .as_deref()
                    .is_some_and(|c| c.len() >= 7 && brief.contains(c))
            };
            let Some(index) = items
                .iter()
                .rposition(|i| !i.stage.is_closed() && (same_tree(i) || names_commit(i)))
            else {
                return Ok(None);
            };
            let item = &mut items[index];
            if matches!(item.stage, WorkStage::Writing | WorkStage::Fixing) {
                item.stage = WorkStage::Review;
            }
            index
        } else {
            let title = work::title_from_brief(brief);
            let lower_brief = brief.to_lowercase();
            let continues = |item: &WorkItem| {
                title
                    .as_deref()
                    .is_some_and(|t| t.eq_ignore_ascii_case(&item.title))
                    || same_tree(item)
                    || (item.title.chars().count() >= NAMED_TITLE_MIN
                        && lower_brief.contains(&item.title.to_lowercase()))
            };
            match items
                .iter()
                .rposition(|i| !i.stage.is_closed() && continues(i))
            {
                Some(index) => {
                    let item = &mut items[index];
                    if matches!(
                        item.stage,
                        WorkStage::Review
                            | WorkStage::Checks
                            | WorkStage::Ready
                            | WorkStage::NeedsYou
                    ) {
                        item.stage = WorkStage::Fixing;
                    }
                    index
                }
                None => {
                    items.push(WorkItem {
                        id: new_id(),
                        session: parent.clone(),
                        title: title.unwrap_or_else(|| "Helper work".into()),
                        stage: WorkStage::Writing,
                        note: None,
                        helpers: vec![],
                        commit: None,
                        updated_ms: now,
                        derived: Default::default(),
                    });
                    items.len() - 1
                }
            }
        };
        let item = &mut items[index];
        item.helpers.push(helper.clone());
        item.updated_ms = now;
        g.store.save_work_item(item)?;
        Ok(Some(parent))
    }

    /// `styr work`: agents act on their own session's items; the owner on any.
    pub(super) fn handle_work(
        &self,
        caller: LocalCaller<'_>,
        session: Option<SessionId>,
        action: WorkAction,
    ) -> Result<Response> {
        let own = caller
            .launch()?
            .and_then(|launch| self.session_of_launch(launch))
            .map(|s| s.id);
        let target = match (session, own) {
            (Some(session), own) => {
                ensure!(
                    caller.is_owner() || own.as_ref() == Some(&session),
                    "only the owner can change another session's work items; run this from that session"
                );
                Some(session)
            }
            (None, Some(own)) => Some(own),
            (None, None) => {
                ensure!(
                    caller.is_owner(),
                    "run this from a shared Styrman agent session, or use --session from your own terminal"
                );
                None
            }
        };
        let needs_session = || {
            target.clone().context(
                "name the session with --session <id> (see `styr status`), or run this from the agent's own session",
            )
        };
        let items = match action {
            WorkAction::List => match &target {
                Some(session) => self.work_items(session)?,
                None => {
                    let g = self.lock();
                    let mut items = g.store.all_work_items()?;
                    for item in &mut items {
                        derive(&g, item);
                    }
                    items
                }
            },
            WorkAction::Add { title, stage, note } => {
                let session = needs_session()?;
                ensure!(
                    self.lock().store.session(&session)?.is_some(),
                    "unknown session {session}"
                );
                let title = one_line(&title, TITLE_MAX).context("the title is empty")?;
                let item = WorkItem {
                    id: new_id(),
                    session: session.clone(),
                    title,
                    stage: stage.unwrap_or(WorkStage::Writing),
                    note: note.as_deref().and_then(|n| one_line(n, NOTE_MAX)),
                    helpers: vec![],
                    commit: None,
                    updated_ms: now_ms(),
                    derived: Default::default(),
                };
                let mut item = item;
                {
                    let g = self.lock();
                    g.store.save_work_item(&item)?;
                    derive(&g, &mut item);
                }
                self.work_changed(&session);
                vec![item]
            }
            WorkAction::Set {
                item,
                stage,
                note,
                title,
                commit,
            } => {
                ensure!(
                    stage.is_some() || note.is_some() || title.is_some() || commit.is_some(),
                    "say what to change: --stage, --note, --title or --commit"
                );
                let mut found = {
                    let g = self.lock();
                    match &target {
                        Some(session) => find(&g.store.work_items(session)?, &item)?.clone(),
                        // The owner's own terminal: an item id from any session.
                        None => g.store.work_item(item.trim())?.context(
                            "name the session with --session <id>, or give the item's full id",
                        )?,
                    }
                };
                if let Some(stage) = stage {
                    found.stage = stage;
                }
                if let Some(note) = note {
                    found.note = one_line(&note, NOTE_MAX);
                }
                if let Some(title) = title {
                    found.title = one_line(&title, TITLE_MAX).context("the title is empty")?;
                }
                if let Some(commit) = commit {
                    found.commit = one_line(&commit, 64);
                }
                found.updated_ms = now_ms();
                self.lock().store.save_work_item(&found)?;
                self.work_changed(&found.session);
                derive(&self.lock(), &mut found);
                vec![found]
            }
        };
        Ok(Response::WorkItems { items })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use std::{path::Path, sync::Arc};
    use styr_core::checks::{ChecksRun, ChecksState};
    use styr_core::event::{EventKind, EventSource, ToolInfo, ToolKind, TurnEndReason};
    use styr_core::ids::{AgentKind, NativeSessionRef};
    use styr_core::ipc::{Request, SessionUpdate};

    const OWNER: u32 = 4_300_001;
    const WRAPPER: u32 = 4_300_002;
    const AGENT: u32 = 4_300_003;
    const OTHER_WRAPPER: u32 = 4_300_004;
    const OTHER_AGENT: u32 = 4_300_005;
    const HUMAN_SHELL: u32 = 4_300_006;
    const LOGIN: u32 = 4_300_007;

    fn daemon() -> Arc<Daemon> {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        d.set_test_processes(&[
            (OWNER, HUMAN_SHELL, "styr", false),
            (HUMAN_SHELL, LOGIN, "zsh", false),
            (LOGIN, 1, "login", false),
            (WRAPPER, 1, "styr", true),
            (AGENT, WRAPPER, "styr", false),
            (OTHER_WRAPPER, 1, "styr", true),
            (OTHER_AGENT, OTHER_WRAPPER, "styr", false),
        ]);
        d.callers.note_wrapper("lead", Some(WRAPPER));
        d.callers.note_wrapper("other", Some(OTHER_WRAPPER));
        d
    }

    /// A shared fake session in `cwd`, linked to wrapper launch `launch`.
    fn session(d: &Daemon, launch: &str, cwd: &str) -> SessionId {
        let native = NativeSessionRef::new(AgentKind::Claude, launch);
        d.ingest(
            &SessionUpdate {
                cwd: Some(cwd.into()),
                ..SessionUpdate::for_native(native.clone())
            },
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        let id = d.set_sharing(&native, true).unwrap();
        d.terminals.link_pending(&id, launch);
        id
    }

    fn work(action: WorkAction, session: Option<SessionId>, launch: Option<&str>) -> Request {
        Request::Work {
            action,
            session,
            launch_id: launch.map(str::to_owned),
        }
    }

    fn set_stage(item: &str, stage: WorkStage) -> WorkAction {
        WorkAction::Set {
            item: item.into(),
            stage: Some(stage),
            note: None,
            title: None,
            commit: None,
        }
    }

    fn items(response: Response) -> Vec<WorkItem> {
        match response {
            Response::WorkItems { items } => items,
            other => panic!("expected work items, got {other:?}"),
        }
    }

    /// A helper started through the ordinary launcher (only the terminal is fake).
    fn start_helper(
        d: &Arc<Daemon>,
        parent: &SessionId,
        cwd: &Path,
        brief: &str,
        read_only: bool,
    ) -> SessionId {
        let mut launch = super::super::context_packs::pack_launch(AgentKind::Claude, cwd, brief);
        launch.parent = Some(parent.clone());
        launch.read_only = read_only;
        d.launch_usage_session_with(
            launch,
            None,
            |agent, launch, prompt, size, include_handoffs| {
                d.launch_at_with_id(
                    agent,
                    PathBuf::from(&launch.cwd),
                    prompt,
                    launch.device.clone(),
                    None,
                    None,
                    crate::launcher::random_hex(),
                    size,
                    None,
                    launch.area.as_deref(),
                    include_handoffs,
                    |_, _, _, _, _| Ok("fake"),
                )
            },
        )
        .unwrap()
    }

    #[tokio::test]
    async fn starting_a_helper_creates_an_item_and_a_follow_up_joins_it() {
        let d = daemon();
        let repo = tempfile::tempdir().unwrap();
        let tree = tempfile::tempdir().unwrap();
        let lead = session(&d, "lead", &repo.path().to_string_lossy());
        let mut bus = d.subscribe();

        let first = start_helper(
            &d,
            &lead,
            repo.path(),
            "GOAL: A Work strip in the session's conversation view\n\nFILES: …",
            false,
        );
        let changed = tokio::time::timeout(std::time::Duration::from_secs(5), async {
            loop {
                if let Ok(BusMsg::WorkItemsChanged(s)) = bus.recv().await {
                    break s;
                }
            }
        })
        .await
        .expect("a work items change on the bus");
        assert_eq!(changed, lead, "phones of the lead hear about it");
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 1);
        assert_eq!(
            list[0].title,
            "A Work strip in the session's conversation view"
        );
        assert_eq!(list[0].stage, WorkStage::Writing);
        assert_eq!(list[0].helpers, vec![first.clone()]);
        assert!(
            !list[0].derived.helpers_finished,
            "it hasn't said anything yet"
        );

        // The brief names the item: same item. Something else: a new one.
        let again = start_helper(
            &d,
            &lead,
            repo.path(),
            "Fix the review findings in: A Work strip in the session's conversation view",
            false,
        );
        let other = start_helper(&d, &lead, tree.path(), "Speed up the night chart", false);
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[0].helpers, vec![first.clone(), again]);
        assert_eq!(list[1].title, "Speed up the night chart");
        assert_eq!(list[1].helpers, vec![other.clone()]);

        // A reviewer of the second item's worktree moves it to review; a reviewer
        // of nothing known (the lead's own folder) files nothing.
        let reviewer = start_helper(&d, &lead, tree.path(), "Perform a read-only review", true);
        start_helper(&d, &lead, repo.path(), "Perform a read-only review", true);
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list.len(), 2);
        assert_eq!(list[1].stage, WorkStage::Review);
        assert_eq!(list[1].helpers.last(), Some(&reviewer));
        assert_eq!(list[0].stage, WorkStage::Writing);

        // Helpers stopping are reported, not turned into a stage.
        for helper in &list[0].helpers {
            let native = d.lock().store.session(helper).unwrap().unwrap().native;
            d.ingest(
                &SessionUpdate::for_native(native),
                EventSource::Hook,
                vec![EventKind::TurnEnded {
                    turn: None,
                    reason: TurnEndReason::EndTurn,
                    last_message: Some("Done: committed abc1234".into()),
                }],
            )
            .unwrap();
        }
        let list = d.work_items(&lead).unwrap();
        assert!(list[0].derived.helpers_finished);
        assert_eq!(list[0].stage, WorkStage::Writing);
        assert!(list[0].derived.checks.is_none());

        // A helper with an open question: the item needs you, its stage untouched.
        let native = d.lock().store.session(&other).unwrap().unwrap().native;
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Hook,
            vec![EventKind::PermissionRequested {
                request: "Q1".into(),
                call: None,
                tool: ToolInfo {
                    name: "AskUserQuestion".into(),
                    kind: ToolKind::Other,
                    title: "Which colour?".into(),
                    input: serde_json::Value::Null,
                    locations: vec![],
                },
                reason: None,
                options: vec![],
                expires_at_ms: None,
                decided_by: None,
            }],
        )
        .unwrap();
        let list = d.work_items(&lead).unwrap();
        assert_eq!(list[1].derived.asking.as_ref(), Some(&other));
        assert_eq!(list[1].shown_stage(), WorkStage::NeedsYou);
        assert_eq!(list[1].stage, WorkStage::Review, "stored stage unchanged");
        assert_eq!(list[0].shown_stage(), WorkStage::Writing);

        // Checks attach by helper session, and by the helper's own worktree; the
        // lead's folder is shared by everything, so a run there attaches to nothing.
        let run =
            |id: &str, session: Option<&SessionId>, root: PathBuf, at: i64, state| ChecksRun {
                brief: ChecksBrief {
                    run: id.into(),
                    state,
                    summary: format!("{id} summary"),
                    passed: None,
                    failed: None,
                    started_ms: at,
                    duration_ms: None,
                    inferred: false,
                    failure: None,
                },
                session: session.cloned(),
                root,
                commands: vec![],
                output: String::new(),
                truncated: false,
                freshness: None,
            };
        let tree_root = d
            .lock()
            .store
            .session(&other)
            .unwrap()
            .unwrap()
            .cwd
            .unwrap();
        let lead_root = d.lock().store.session(&lead).unwrap().unwrap().cwd.unwrap();
        {
            let mut g = d.lock();
            g.store
                .save_checks_run(
                    &run(
                        "by-session",
                        Some(&first),
                        lead_root.clone(),
                        10,
                        ChecksState::Passed,
                    ),
                    None,
                    None,
                )
                .unwrap();
            g.store
                .save_checks_run(
                    &run("by-tree", None, tree_root, 20, ChecksState::Failed),
                    None,
                    None,
                )
                .unwrap();
            g.store
                .save_checks_run(
                    &run("in-lead-folder", None, lead_root, 30, ChecksState::Passed),
                    None,
                    None,
                )
                .unwrap();
        }
        let list = d.work_items(&lead).unwrap();
        assert_eq!(
            list[0].derived.checks.as_ref().map(|c| c.run.as_str()),
            Some("by-session")
        );
        assert_eq!(
            list[1].derived.checks.as_ref().map(|c| c.run.as_str()),
            Some("by-tree")
        );
        assert_eq!(
            list[1].derived.checks.as_ref().unwrap().state,
            ChecksState::Failed
        );
        assert_eq!(
            list[0].stage,
            WorkStage::Writing,
            "a passing run is not Ready"
        );

        // Progress: the stages it went through, and the newest status.
        let stages: Vec<_> = list[1].derived.steps.iter().map(|s| s.stage).collect();
        assert_eq!(stages, [WorkStage::Writing, WorkStage::Review]);
        assert!(list[1].derived.steps[0].at_ms <= list[1].derived.steps[1].at_ms);
        let latest = list[1].derived.latest.as_ref().unwrap();
        assert!(latest.text.contains("Which colour?"), "{latest:?}");
    }

    #[tokio::test]
    async fn the_agent_sets_its_own_items_and_no_one_elses() {
        let d = daemon();
        let lead = session(&d, "lead", "/tmp/work-lead");
        let other = session(&d, "other", "/tmp/work-other");

        let added = items(
            d.handle_from_peer(
                work(
                    WorkAction::Add {
                        title: "Mail caller check".into(),
                        stage: None,
                        note: None,
                    },
                    None,
                    Some("lead"),
                ),
                Some(AGENT),
            )
            .await,
        );
        assert_eq!(added[0].session, lead);
        let id = added[0].id.clone();

        // By number, with a note and a commit.
        let set = items(
            d.handle_from_peer(
                work(
                    WorkAction::Set {
                        item: "1".into(),
                        stage: Some(WorkStage::Ready),
                        note: Some("checks green,\n ready to install".into()),
                        title: Some("Mail: caller check".into()),
                        commit: Some("16fc9c29".into()),
                    },
                    None,
                    Some("lead"),
                ),
                Some(AGENT),
            )
            .await,
        );
        assert_eq!(set[0].id, id);
        assert_eq!(set[0].stage, WorkStage::Ready);
        assert_eq!(
            set[0].note.as_deref(),
            Some("checks green, ready to install")
        );
        assert_eq!(set[0].title, "Mail: caller check");
        assert_eq!(set[0].commit.as_deref(), Some("16fc9c29"));

        // Another agent: not with --session, not with the lead's launch id.
        let refused = |r: Response, why: &str| {
            assert!(
                matches!(&r, Response::Error { message } if message.contains(why)),
                "{r:?} should say {why}"
            )
        };
        refused(
            d.handle_from_peer(
                work(
                    set_stage(&id, WorkStage::Dropped),
                    Some(lead.clone()),
                    Some("other"),
                ),
                Some(OTHER_AGENT),
            )
            .await,
            "only the owner",
        );
        refused(
            d.handle_from_peer(
                work(set_stage(&id, WorkStage::Dropped), None, Some("lead")),
                Some(OTHER_AGENT),
            )
            .await,
            "does not belong",
        );
        // Its own session doesn't have the item.
        refused(
            d.handle_from_peer(
                work(set_stage(&id, WorkStage::Dropped), None, Some("other")),
                Some(OTHER_AGENT),
            )
            .await,
            "no work item",
        );
        assert!(
            items(
                d.handle_from_peer(
                    work(WorkAction::List, None, Some("other")),
                    Some(OTHER_AGENT)
                )
                .await
            )
            .is_empty()
        );
        assert_eq!(d.work_items(&lead).unwrap()[0].stage, WorkStage::Ready);

        // The owner may edit any session's items, by title too.
        let owner = items(
            d.handle_from_peer(
                work(
                    set_stage("mail: caller CHECK", WorkStage::Installed),
                    Some(lead.clone()),
                    None,
                ),
                Some(OWNER),
            )
            .await,
        );
        assert_eq!(owner[0].stage, WorkStage::Installed);
        assert_eq!(
            items(
                d.handle_from_peer(work(WorkAction::List, None, None), Some(OWNER))
                    .await
            )
            .len(),
            1
        );
        let _ = other;
    }

    #[test]
    fn the_work_list_groups_counts_and_bounds() {
        let mut store = Store::open_in_memory().unwrap();
        store.insert_device("fake-phone", "Phone", b"h", 1).unwrap();
        let d = Daemon::open(store, vec![]).unwrap();
        let lead = session(&d, "lead", "/tmp/harbor");
        let now = now_ms();
        let save = |id: &str, stage, age: i64| {
            d.lock()
                .store
                .save_work_item(&WorkItem {
                    id: id.into(),
                    session: lead.clone(),
                    title: id.into(),
                    stage,
                    note: None,
                    helpers: vec![],
                    commit: None,
                    updated_ms: now - age,
                    derived: Default::default(),
                })
                .unwrap();
        };
        save("writing", WorkStage::Writing, 5 * 60_000);
        save("fixing-newer", WorkStage::Fixing, 60_000);
        save("ready", WorkStage::Ready, 30 * 60_000);
        save("needs", WorkStage::NeedsYou, 2 * HOUR_MS);
        save("installed-today", WorkStage::Installed, HOUR_MS);
        save("installed-old", WorkStage::Installed, 30 * HOUR_MS);
        save("dropped", WorkStage::Dropped, 0);
        save("stale", WorkStage::Writing, 80 * HOUR_MS);
        // An item of a session this styrd no longer knows.
        d.lock()
            .store
            .save_work_item(&WorkItem {
                id: "orphan".into(),
                session: "GONE".into(),
                title: "orphan".into(),
                stage: WorkStage::Writing,
                note: None,
                helpers: vec![],
                commit: None,
                updated_ms: now,
                derived: Default::default(),
            })
            .unwrap();
        let entries = d.work_feature_entries("fake-phone").unwrap();
        let overview = overview_of(entries);
        let rows: Vec<_> = overview
            .entries
            .iter()
            .map(|e| match e {
                WorkEntry::Feature { item, group, repo } => {
                    assert_eq!(repo.as_deref(), Some("harbor"));
                    (item.id.as_str(), *group)
                }
                _ => unreachable!(),
            })
            .collect();
        assert_eq!(
            rows,
            [
                ("needs", WorkGroup::NeedsYou),
                ("fixing-newer", WorkGroup::Active),
                ("writing", WorkGroup::Active),
                ("ready", WorkGroup::Recent),
                ("installed-today", WorkGroup::Recent),
            ],
            "needs you, active, then ready and recent; newest first in each"
        );
        assert_eq!(
            overview.counts,
            WorkCounts {
                needs_you: 1,
                active: 2,
                ready: 1
            }
        );
        assert_eq!(overview.more, 0);

        // Bounded: the rest is counted, never sent.
        let many: Vec<_> = (0..OVERVIEW_MAX + 5)
            .map(|n| WorkEntry::Night {
                group: WorkGroup::Active,
                id: n.to_string(),
                title: "night".into(),
                state: "building".into(),
                folder: "/tmp".into(),
                error: None,
                at_ms: n as i64,
            })
            .collect();
        let bounded = overview_of(many);
        assert_eq!(bounded.entries.len(), OVERVIEW_MAX);
        assert_eq!(bounded.more, 5);
        assert_eq!(
            bounded.counts.active,
            (OVERVIEW_MAX + 5) as u32,
            "counts cover everything"
        );
    }

    #[test]
    fn phones_stop_getting_long_closed_items() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let s: SessionId = "S".into();
        let now = now_ms();
        for (id, stage, age) in [
            ("open", WorkStage::Writing, 90 * 24 * HOUR_MS),
            ("dropped-now", WorkStage::Dropped, HOUR_MS),
            ("dropped-old", WorkStage::Dropped, 25 * HOUR_MS),
            ("installed-old", WorkStage::Installed, 49 * HOUR_MS),
        ] {
            d.lock()
                .store
                .save_work_item(&WorkItem {
                    id: id.into(),
                    session: s.clone(),
                    title: id.into(),
                    stage,
                    note: None,
                    helpers: vec![],
                    commit: None,
                    updated_ms: now - age,
                    derived: Default::default(),
                })
                .unwrap();
        }
        let ids: Vec<_> = d
            .phone_work_items(&s)
            .unwrap()
            .into_iter()
            .map(|i| i.id)
            .collect();
        assert_eq!(ids, ["open", "dropped-now"]);
    }
}
