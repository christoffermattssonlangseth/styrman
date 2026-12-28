//! Morning brief: what every shared session did in a span, what waits for you and
//! what broke. [`compute`] is pure over the store plus what the daemon knows in
//! memory ([`Extras`]); `Daemon::morning_brief` gathers that.

use super::Daemon;
use crate::store::Store;
use anyhow::Result;
use std::collections::HashMap;
use std::path::Path;
use styr_core::SessionStatus;
use styr_core::checks::ChecksState;
use styr_core::deck::{DeckState, DeckSummary};
use styr_core::event::{EventKind, ToolInfo, TurnEndReason};
use styr_core::ids::{AgentKind, SessionId};
use styr_core::ipc::{AgentCheck, SessionSummary};
use styr_core::jobs::JobOutcome;
use styr_core::morning::{
    BriefBroke, BriefWaiting, BriefWork, BrokeKind, DEFAULT_SPAN_MS, MailNeed, MorningBrief,
    WaitingKind,
};

/// A brief never reads further back than this (it reads every event since then).
const MAX_SPAN_MS: i64 = 3 * 24 * 3600 * 1000;
const MAX_LINE: usize = 140;
const MAX_FILES: usize = 8;
/// The last time any phone (or the CLI) opened the brief.
const SEEN_KEY: &str = "brief.seen";
/// The daily push time, `HH:MM` local; absent: off.
const TIME_KEY: &str = "brief.time";
/// When the last daily push was due (and handled).
const PUSHED_KEY: &str = "brief.pushed";
/// A push that's this late (the Mac slept through it) is skipped.
const LATE_MS: i64 = 3 * 3600 * 1000;

/// What the daemon knows beside the store's events.
#[derive(Default)]
pub struct Extras {
    pub sessions: Vec<SessionSummary>,
    /// Open permission requests: session, the tool asking, since when.
    pub pending: Vec<(SessionId, ToolInfo, i64)>,
    pub decks: Vec<DeckSummary>,
    pub tasks: Vec<styr_core::task::TaskSummary>,
    pub checks: Vec<(AgentKind, AgentCheck)>,
    pub warnings: Vec<String>,
}

pub fn compute(store: &Store, since_ms: i64, now_ms: i64, x: &Extras) -> Result<MorningBrief> {
    let by_id: HashMap<&SessionId, &SessionSummary> =
        x.sessions.iter().map(|s| (&s.id, s)).collect();
    let label = |id: &SessionId| -> String {
        by_id
            .get(id)
            .map(|s| session_label(s))
            .unwrap_or_else(|| "A session".to_owned())
    };

    let worked = super::digest::compute(store, since_ms)?
        .into_iter()
        .filter(|d| d.turns > 0)
        .filter_map(|d| {
            let s = by_id.get(&d.session)?;
            Some(BriefWork {
                agent: s.agent,
                folder: folder_name(s.cwd.as_deref()),
                title: s.name.clone().or_else(|| s.title.clone()),
                turns: d.turns,
                outcome: d.last_answer.as_deref().and_then(one_line),
                files: d
                    .edits
                    .iter()
                    .take(MAX_FILES)
                    .map(|f| relative(f, s.cwd.as_deref()))
                    .collect(),
                running: s.status != SessionStatus::Done,
                last_ms: d.last_ms,
                session: d.session,
            })
        })
        .collect();

    let mut waiting: Vec<BriefWaiting> = x
        .pending
        .iter()
        .filter(|(id, ..)| by_id.contains_key(id))
        .map(|(id, tool, at)| {
            let question = tool.name == "AskUserQuestion" || tool.name == "terminal";
            BriefWaiting {
                kind: if question {
                    WaitingKind::Question
                } else {
                    WaitingKind::Approval
                },
                session: Some(id.clone()),
                deck: None,
                title: label(id),
                detail: if tool.name == "AskUserQuestion" {
                    tool.input["questions"][0]["question"]
                        .as_str()
                        .and_then(one_line)
                } else if tool.name == "terminal" {
                    Some("Waiting for you in its terminal".to_owned())
                } else {
                    one_line(&tool.title)
                },
                since_ms: *at,
            }
        })
        .collect();
    waiting.extend(
        x.decks
            .iter()
            .filter(|d| d.state == DeckState::Open)
            .map(|d| BriefWaiting {
                kind: WaitingKind::Deck,
                session: None,
                deck: Some(d.id.clone()),
                title: d.title.clone(),
                detail: Some(format!("{} of {} answered", d.answered, d.total)),
                since_ms: d.created_ms,
            }),
    );
    waiting.sort_by_key(|w| w.since_ms);

    let mut broke = failures(store, since_ms, &label)?;
    let mut check_lines = vec![];
    for (agent, c) in &x.checks {
        if !c.ok && c.at_ms > since_ms {
            let line = super::agent_watch::check_line(*agent, c);
            check_lines.push(line.clone());
            broke.push(BriefBroke {
                kind: BrokeKind::AgentCheck,
                session: None,
                title: format!(
                    "{} {} check failed",
                    super::agent_watch::agent_name(*agent),
                    c.version
                ),
                detail: Some(line),
                at_ms: c.at_ms,
            });
        }
    }
    broke.sort_by_key(|b| std::cmp::Reverse(b.at_ms));
    broke.extend(
        x.warnings
            .iter()
            .filter(|w| !check_lines.contains(w))
            .map(|w| BriefBroke {
                kind: BrokeKind::Warning,
                session: None,
                title: "Warning".to_owned(),
                detail: Some(w.clone()),
                at_ms: 0,
            }),
    );

    Ok(MorningBrief {
        since_ms,
        until_ms: now_ms,
        worked,
        waiting,
        broke,
        jobs: store.job_runs_since(since_ms)?,
        nights: store.brief_nights(since_ms)?,
        mail: vec![],
        shift: super::night_shift::brief_goals(store, since_ms)?,
        tasks: x
            .tasks
            .iter()
            .filter(|t| t.state == DeckState::Open)
            .cloned()
            .collect(),
    })
}

/// Failed turns (the latest per session) and sessions that ended mid-turn or on a
/// fatal error. An agent quitting while idle is not a failure.
fn failures(
    store: &Store,
    since_ms: i64,
    label: &dyn Fn(&SessionId) -> String,
) -> Result<Vec<BriefBroke>> {
    let mut out: Vec<BriefBroke> = vec![];
    let mut failed: HashMap<SessionId, BriefBroke> = HashMap::new();
    let mut in_turn: HashMap<SessionId, bool> = HashMap::new();
    let mut fatal: HashMap<SessionId, String> = HashMap::new();
    // Each session's latest finished checks run: a failing one is reported.
    let mut checks: HashMap<SessionId, Option<BriefBroke>> = HashMap::new();
    for (id, at, kind) in store.shared_events_after(since_ms)? {
        match kind {
            EventKind::TurnStarted { .. } => {
                in_turn.insert(id, true);
            }
            EventKind::TurnEnded {
                reason,
                last_message,
                ..
            } => {
                in_turn.insert(id.clone(), false);
                if reason == TurnEndReason::Failed {
                    failed.insert(
                        id.clone(),
                        BriefBroke {
                            kind: BrokeKind::FailedTurn,
                            title: label(&id),
                            detail: Some(
                                last_message
                                    .as_deref()
                                    .and_then(one_line)
                                    .unwrap_or_else(|| "A turn failed".to_owned()),
                            ),
                            session: Some(id),
                            at_ms: at,
                        },
                    );
                }
            }
            EventKind::Checks { brief }
                if brief.state != ChecksState::Running && brief.by_command.is_none() =>
            {
                let bad = brief.state.is_bad().then(|| BriefBroke {
                    kind: BrokeKind::ChecksFail,
                    title: label(&id),
                    detail: Some(format!("Claims done, tests fail: {}", brief.summary)),
                    session: Some(id.clone()),
                    at_ms: at,
                });
                checks.insert(id, bad);
            }
            EventKind::Error {
                message,
                fatal: true,
            } => {
                fatal.insert(id, message);
            }
            EventKind::SessionEnded { reason } => {
                let mid_turn = in_turn.remove(&id).unwrap_or(false);
                let error = fatal.remove(&id);
                if mid_turn || error.is_some() {
                    let detail = error
                        .or(reason)
                        .and_then(|r| one_line(&r))
                        .unwrap_or_else(|| "It ended in the middle of a turn".to_owned());
                    out.push(BriefBroke {
                        kind: BrokeKind::SessionDied,
                        title: label(&id),
                        session: Some(id),
                        detail: Some(detail),
                        at_ms: at,
                    });
                }
            }
            _ => {}
        }
    }
    out.extend(failed.into_values());
    out.extend(checks.into_values().flatten());
    Ok(out)
}

fn session_label(s: &SessionSummary) -> String {
    let name = s.name.as_deref().or(s.title.as_deref());
    match (folder_name(s.cwd.as_deref()), name) {
        (Some(f), Some(t)) => format!("{f} · {t}"),
        (Some(f), None) => f,
        (None, Some(t)) => t.to_owned(),
        (None, None) => format!("{} session", super::agent_watch::agent_name(s.agent)),
    }
}

fn folder_name(cwd: Option<&Path>) -> Option<String> {
    Some(cwd?.file_name()?.to_string_lossy().into_owned())
}

fn relative(file: &str, cwd: Option<&Path>) -> String {
    cwd.and_then(|c| Path::new(file).strip_prefix(c).ok())
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| file.to_owned())
}

/// The first non-empty line, without Markdown heading marks, at most [`MAX_LINE`] chars.
fn one_line(text: &str) -> Option<String> {
    let line = text
        .lines()
        .map(|l| l.trim().trim_start_matches('#').trim())
        .find(|l| !l.is_empty())?;
    if line.chars().count() <= MAX_LINE {
        return Some(line.to_owned());
    }
    let mut out: String = line.chars().take(MAX_LINE - 1).collect();
    out.truncate(out.trim_end().len());
    out.push('…');
    Some(out)
}

/// The span to cover when none is given: since `device` last opened the brief, else
/// since anyone did, else [`DEFAULT_SPAN_MS`]; never more than [`MAX_SPAN_MS`].
pub fn default_since(seen_device: Option<i64>, seen_any: Option<i64>, now_ms: i64) -> i64 {
    seen_device
        .or(seen_any)
        .unwrap_or(now_ms - DEFAULT_SPAN_MS)
        .max(now_ms - MAX_SPAN_MS)
}

fn seen_key(device: Option<&str>) -> String {
    match device {
        Some(d) => format!("{SEEN_KEY}.{d}"),
        None => SEEN_KEY.to_owned(),
    }
}

/// Whether the daily push at `hh:mm` is due now: its latest slot has passed, less
/// than [`LATE_MS`] ago, and wasn't handled yet. Returns that slot.
pub fn push_due((hh, mm): (u32, u32), handled_ms: Option<i64>, now_ms: i64) -> Option<i64> {
    let slot = crate::daemon::night::plan::next_local(hh, mm, now_ms - 24 * 3600 * 1000);
    (slot <= now_ms && now_ms - slot < LATE_MS && handled_ms.is_none_or(|h| h < slot))
        .then_some(slot)
}

/// Whether a brief is worth a push: anything but standing warnings.
pub fn worth_pushing(b: &MorningBrief) -> bool {
    // A job run that changed nothing isn't news; one to review or that failed is.
    b.jobs
        .iter()
        .any(|r| matches!(r.outcome, JobOutcome::Ready | JobOutcome::Failed))
        || !b.worked.is_empty()
        || !b.nights.is_empty()
        || !b.waiting.is_empty()
        || !b.tasks.is_empty()
        || !b.mail.is_empty()
        || !b.shift.is_empty()
        || b.broke.iter().any(|x| x.kind != BrokeKind::Warning)
}

pub fn notification(b: &MorningBrief) -> crate::push::Notification {
    crate::push::Notification {
        title: "Morning brief".to_owned(),
        body: b.headline(),
        session: None,
        category: Some("BRIEF"),
        collapse_id: Some("morning-brief".to_owned()),
        request: None,
    }
}

fn add_mail(brief: &mut MorningBrief, (mail, warnings): (Vec<MailNeed>, Vec<String>)) {
    brief.mail = mail;
    brief
        .broke
        .extend(warnings.into_iter().map(|detail| BriefBroke {
            kind: BrokeKind::Warning,
            session: None,
            title: "Mail".into(),
            detail: Some(detail),
            at_ms: 0,
        }));
}

/// Push the morning brief at `styr config brief-time`, once a day.
pub async fn run(daemon: std::sync::Arc<Daemon>, mut stop: tokio::sync::watch::Receiver<bool>) {
    loop {
        let d = daemon.clone();
        let base = tokio::task::spawn_blocking(move || {
            // Refresh legacy deck answer caches even when no phone is polling.
            let _ = d.list_decks();
            d.notify_completed_tasks();
            if !d.take_brief_slot(super::now_ms()) {
                return None;
            }
            d.morning_brief(None, None).ok()
        })
        .await
        .unwrap_or_default();
        let briefs = if let Some(base) = base {
            let mail = daemon.brief_mail(&base).await;
            let d = daemon.clone();
            tokio::task::spawn_blocking(move || {
                d.briefs_for_push_from(base, mail).unwrap_or_default()
            })
            .await
            .unwrap_or_default()
        } else {
            vec![]
        };
        for (person, brief) in briefs {
            if let Some(person) = person {
                daemon
                    .push_to_person_filtered(&person, &notification(&brief), false)
                    .await;
            } else {
                daemon.push_to_devices(&notification(&brief), false).await;
            }
        }
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return,
            _ = tokio::time::sleep(std::time::Duration::from_secs(60)) => {}
        }
    }
}

impl Daemon {
    /// Owners get the full brief; team members only get their own open tasks.
    #[cfg(test)]
    pub(super) fn briefs_for_push(&self) -> Result<Vec<(Option<String>, MorningBrief)>> {
        self.briefs_for_push_from(self.morning_brief(None, None)?, Default::default())
    }

    fn briefs_for_push_from(
        &self,
        mut base: MorningBrief,
        mail: (Vec<MailNeed>, Vec<String>),
    ) -> Result<Vec<(Option<String>, MorningBrief)>> {
        use crate::policy::{Mode, Role};
        if self.lock().store.team_mode()? == Mode::Personal {
            add_mail(&mut base, mail);
            return Ok(if worth_pushing(&base) {
                vec![(None, base)]
            } else {
                vec![]
            });
        }
        let people = self.lock().store.people()?;
        let mail_owner = people
            .iter()
            .find(|p| p.role == Role::Owner)
            .map(|p| p.id.clone());
        let mut mail = Some(mail);
        Ok(people
            .into_iter()
            .filter(|p| p.role >= Role::Member)
            .filter_map(|person| {
                let queue = self.task_queue(Some(&person), false).ok()?;
                let mut brief = if person.role == Role::Owner {
                    let mut brief = base.clone();
                    if mail_owner.as_deref() == Some(&person.id)
                        && let Some(mail) = mail.take()
                    {
                        add_mail(&mut brief, mail);
                    }
                    brief
                } else {
                    MorningBrief {
                        since_ms: base.since_ms,
                        until_ms: base.until_ms,
                        ..Default::default()
                    }
                };
                brief.tasks = queue
                    .into_iter()
                    .filter(|t| {
                        t.state == DeckState::Open
                            && self.task_claim_kind(&t.id).ok()
                                == Some(styr_core::team::ClaimKind::Task)
                    })
                    .collect();
                worth_pushing(&brief).then_some((Some(person.id), brief))
            })
            .collect())
    }

    pub(crate) fn can_receive_brief_push(&self, device: &str) -> Result<bool> {
        let g = self.lock();
        let Some(person) = g.store.active_phone_person(device)? else {
            return Ok(false);
        };
        if g.store.team_mode()? == crate::policy::Mode::Personal {
            return Ok(true);
        }
        Ok(!g.store.reauth_required(device)?
            && person.is_some_and(|p| p.role >= crate::policy::Role::Member))
    }

    pub fn brief_time(&self) -> Result<Option<String>> {
        self.lock().store.meta(TIME_KEY)
    }

    /// `"08:00"` turns the daily push on, `"off"` turns it off.
    pub fn set_brief_time(&self, time: &str) -> Result<()> {
        let mut g = self.lock();
        if matches!(time.trim(), "off" | "") {
            return g.store.delete_meta(TIME_KEY);
        }
        let (h, m) = crate::daemon::night::plan::clock(time)?;
        g.store.set_meta(TIME_KEY, &format!("{h:02}:{m:02}"))?;
        // From now on: a time that passed earlier today waits for tomorrow.
        g.store.set_meta(PUSHED_KEY, &super::now_ms().to_string())
    }

    /// The notification to send if the daily push is due at `now_ms` and the brief
    /// has something in it; marks the slot handled either way.
    fn take_brief_slot(&self, now_ms: i64) -> bool {
        self.record_brief_slot(now_ms).is_some()
    }

    fn record_brief_slot(&self, now_ms: i64) -> Option<()> {
        let (time, handled) = {
            let g = self.lock();
            let time = g.store.meta(TIME_KEY).ok().flatten()?;
            let handled = g
                .store
                .meta(PUSHED_KEY)
                .ok()
                .flatten()
                .and_then(|v| v.parse().ok());
            (crate::daemon::night::plan::clock(&time).ok()?, handled)
        };
        let slot = push_due(time, handled, now_ms)?;
        if let Err(e) = self.lock().store.set_meta(PUSHED_KEY, &slot.to_string()) {
            tracing::warn!("recording the morning brief push: {e:#}");
        }
        Some(())
    }

    #[cfg(test)]
    pub fn brief_push_now(&self, now_ms: i64) -> Option<crate::push::Notification> {
        if !self.take_brief_slot(now_ms) {
            return None;
        }
        match self.morning_brief(None, None) {
            Ok(b) if worth_pushing(&b) => Some(notification(&b)),
            Ok(_) => None,
            Err(e) => {
                tracing::warn!("morning brief: {e:#}");
                None
            }
        }
    }

    /// The brief since `since_ms`, or since `device` last looked (see [`default_since`]).
    pub fn morning_brief(
        &self,
        since_ms: Option<i64>,
        device: Option<&str>,
    ) -> Result<MorningBrief> {
        let now = super::now_ms();
        let since = match since_ms {
            Some(s) => s.max(now - MAX_SPAN_MS),
            None => {
                let g = self.lock();
                let read = |k: String| g.store.meta(&k).ok().flatten().and_then(|v| v.parse().ok());
                let device_seen = device.and_then(|d| read(seen_key(Some(d))));
                default_since(device_seen, read(seen_key(None)), now)
            }
        };
        let sessions = self.summaries(false)?;
        let pending = {
            let g = self.lock();
            let mut list = vec![];
            for s in &sessions {
                let Some(t) = g.trackers.get(&s.id) else {
                    continue;
                };
                for r in t.open_requests() {
                    if let Some((tool, _)) = g.store.permission_request(&s.id, r)? {
                        list.push((s.id.clone(), tool, s.spoke_ms.unwrap_or(s.updated_ms)));
                    }
                }
            }
            list
        };
        let person = device.and_then(|id| self.lock().store.person_for_device(id).ok().flatten());
        let decks = self.list_decks().unwrap_or_default();
        let tasks = self
            .task_queue(person.as_ref(), device.is_none())
            .unwrap_or_default()
            .into_iter()
            .filter(|t| !decks.iter().any(|d| d.id == t.id))
            .collect();
        let extras = Extras {
            pending,
            decks,
            tasks,
            checks: AgentKind::ALL
                .into_iter()
                .filter_map(|a| Some((a, self.last_check(a)?)))
                .collect(),
            warnings: self.warnings(),
            sessions,
        };
        let mut brief = compute(&self.lock().store, since, now, &extras)?;
        if let Some(device) = device
            && !self.shift_visible(device)?
        {
            brief.shift.clear();
        }
        Ok(brief)
    }

    /// Night shift goals and reports are for the owner's devices only.
    fn shift_visible(&self, device: &str) -> Result<bool> {
        let g = self.lock();
        if g.store.team_mode()? == crate::policy::Mode::Personal {
            return Ok(true);
        }
        Ok(g.store
            .person_for_device(device)?
            .is_some_and(|p| p.role == crate::policy::Role::Owner))
    }

    pub(crate) async fn morning_brief_with_mail(
        self: &std::sync::Arc<Self>,
        since_ms: Option<i64>,
        device: Option<String>,
        include_mail: bool,
    ) -> Result<MorningBrief> {
        let d = self.clone();
        let brief_device = device.clone();
        let mut brief =
            tokio::task::spawn_blocking(move || d.morning_brief(since_ms, brief_device.as_deref()))
                .await??;
        if include_mail && self.brief_mail_visible(device.as_deref())? {
            let mail = self.brief_mail(&brief).await;
            if self.brief_mail_visible(device.as_deref())? {
                add_mail(&mut brief, mail);
            }
        }
        Ok(brief)
    }

    async fn brief_mail(&self, brief: &MorningBrief) -> (Vec<MailNeed>, Vec<String>) {
        match self.data_dir() {
            Some(dir) => self.mail.gather(&dir, brief.since_ms, brief.until_ms).await,
            None => Default::default(),
        }
    }

    fn brief_mail_visible(&self, device: Option<&str>) -> Result<bool> {
        let Some(device) = device else {
            return Ok(true);
        };
        let g = self.lock();
        let Some(person) = g.store.active_phone_person(device)? else {
            return Ok(false);
        };
        if g.store.team_mode()? == crate::policy::Mode::Personal {
            return Ok(true);
        }
        Ok(!g.store.reauth_required(device)?
            && person.is_some_and(|p| {
                p.role == crate::policy::Role::Owner
                    && super::mail::team_owner(&g.store).ok().flatten().as_deref() == Some(&p.id)
            }))
    }

    /// `device` (or the CLI, `None`) has seen the brief up to now. `shift` are the
    /// night shift goals it showed: an app that can't show them lists none.
    pub fn mark_brief_seen(&self, device: Option<&str>, shift: &[String]) -> Result<()> {
        let now = super::now_ms().to_string();
        let owner = match device {
            Some(device) => self.shift_visible(device)?,
            None => false,
        };
        let mut g = self.lock();
        g.store.set_meta(&seen_key(None), &now)?;
        if device.is_some() {
            g.store.set_meta(&seen_key(device), &now)?;
        }
        // Only the owner's look lets the night shift take more goals.
        if owner && !shift.is_empty() {
            super::night_shift::mark_reviewed(&mut g.store, Some(shift))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;
    use styr_core::deck::DeckLabels;
    use styr_core::event::{EventSource, ToolKind};
    use styr_core::ids::{MessageId, NativeSessionRef};
    use styr_core::ipc::SessionUpdate;

    fn session(store: &mut Store, native: &str, cwd: &str) -> SessionSummary {
        let (rec, _) = store
            .upsert_session(
                &SessionUpdate {
                    native: Some(NativeSessionRef::new(AgentKind::Claude, native)),
                    cwd: Some(cwd.into()),
                    ..Default::default()
                },
                100,
            )
            .unwrap();
        store.set_shared(&rec.id, true, 100).unwrap();
        SessionSummary {
            project: None,
            id: rec.id,
            agent: AgentKind::Claude,
            native_id: native.into(),
            cwd: Some(PathBuf::from(cwd)),
            title: Some(format!("{native} title")),
            model: None,
            shared: true,
            worker: false,
            notify_replies: false,
            status: SessionStatus::Waiting,
            waiting_on: Vec::new(),
            checkout_activity: None,
            edit_overlap: false,
            created_ms: 100,
            updated_ms: 100,
            last_seq: 0,
            spoke_ms: None,
            in_terminal_wrapper: false,
            can_type_now: false,
            terminal_menu_open: false,
            accepts_prompts: false,
            activity: None,
            mode: None,
            helper_of: None,
            asked_by: None,
            name: None,
            role: None,
            effort: None,
            outdated: false,
            behind: false,
            agent_updated: false,
            out_of_budget: None,
            checks: None,
            viewer_owns_session: false,
            own_branch: None,
            own_branch_repo: None,
            form_title: None,
            token_usage: None,
            ladder: None,
            long_session: None,
            auto_fresh: false,
            auto_fresh_locked: false,
            fresh_state_folder: None,
            size: None,
        }
    }

    fn add(store: &mut Store, id: &SessionId, at: i64, kind: EventKind) {
        store.append(id, EventSource::Hook, kind, at).unwrap();
    }

    fn turn(store: &mut Store, id: &SessionId, at: i64, reason: TurnEndReason, msg: &str) {
        add(store, id, at, EventKind::TurnStarted { turn: None });
        add(
            store,
            id,
            at + 1,
            EventKind::TurnEnded {
                turn: None,
                reason,
                last_message: Some(msg.into()),
            },
        );
    }

    fn tool(name: &str, title: &str, input: serde_json::Value) -> ToolInfo {
        ToolInfo {
            name: name.into(),
            kind: ToolKind::Execute,
            title: title.into(),
            input,
            locations: vec![],
        }
    }

    #[test]
    fn worked_lists_sessions_with_turns_in_the_span() {
        let mut store = Store::open_in_memory().unwrap();
        let a = session(&mut store, "a", "/w/styrman");
        let mut b = session(&mut store, "b", "/w/lunta");
        b.status = SessionStatus::Done;
        let old = session(&mut store, "old", "/w/old");
        turn(&mut store, &old.id, 500, TurnEndReason::EndTurn, "before");
        turn(&mut store, &a.id, 2000, TurnEndReason::EndTurn, "first");
        add(
            &mut store,
            &a.id,
            2100,
            EventKind::AssistantMessage {
                message: MessageId::from("m"),
                text: "## Done\nAll tests pass.".into(),
                mode: styr_core::event::TextMode::Final,
            },
        );
        add(
            &mut store,
            &a.id,
            2150,
            EventKind::ToolCall {
                call: "c".into(),
                tool: ToolInfo {
                    kind: ToolKind::Edit,
                    locations: vec!["/w/styrman/src/lib.rs".into()],
                    ..tool("Edit", "Edit", serde_json::json!({}))
                },
                status: styr_core::event::ToolStatus::Completed,
                output: None,
            },
        );
        turn(&mut store, &a.id, 2200, TurnEndReason::EndTurn, "");
        turn(&mut store, &b.id, 3000, TurnEndReason::EndTurn, "Merged.");
        let x = Extras {
            sessions: vec![a.clone(), b.clone(), old],
            ..Default::default()
        };
        let brief = compute(&store, 1000, 5000, &x).unwrap();
        assert_eq!(brief.worked.len(), 2, "{:?}", brief.worked);
        let (wb, wa) = (&brief.worked[0], &brief.worked[1]);
        assert_eq!((wb.session.clone(), wb.running), (b.id, false));
        assert_eq!(wb.outcome.as_deref(), Some("Merged."));
        assert_eq!(wa.session, a.id);
        assert_eq!(wa.turns, 2);
        assert!(wa.running);
        assert_eq!(wa.folder.as_deref(), Some("styrman"));
        assert_eq!(wa.title.as_deref(), Some("a title"));
        assert_eq!(wa.outcome.as_deref(), Some("Done"));
        assert_eq!(wa.files, vec!["src/lib.rs".to_owned()]);
        assert!(brief.waiting.is_empty() && brief.broke.is_empty());
        assert_eq!(brief.headline(), "2 sessions worked");
    }

    #[test]
    fn waiting_has_approvals_questions_and_open_decks_oldest_first() {
        let mut store = Store::open_in_memory().unwrap();
        let a = session(&mut store, "a", "/w/styrman");
        let deck = |id: &str, state, created_ms| DeckSummary {
            id: id.into(),
            title: format!("deck {id}"),
            source: "s".into(),
            folder: "/w".into(),
            state,
            answered: 1,
            total: 4,
            created_ms,
            labels: DeckLabels::parse("right=yes,left=no").unwrap(),
            notice: None,
            reviewers: vec![],
            annotators: vec![],
            pending: None,
        };
        let x = Extras {
            sessions: vec![a.clone()],
            pending: vec![
                (
                    a.id.clone(),
                    tool("Bash", "Run `cargo test`", serde_json::json!({})),
                    300,
                ),
                (
                    a.id.clone(),
                    tool(
                        "AskUserQuestion",
                        "Question",
                        serde_json::json!({"questions": [{"question": "Which one?"}]}),
                    ),
                    100,
                ),
                // A session that's gone (forgotten) isn't listed.
                (
                    SessionId::from("gone"),
                    tool("Bash", "x", serde_json::json!({})),
                    1,
                ),
            ],
            decks: vec![
                deck("open", DeckState::Open, 200),
                deck("done", DeckState::Done, 50),
            ],
            ..Default::default()
        };
        let brief = compute(&store, 1000, 5000, &x).unwrap();
        let kinds: Vec<_> = brief.waiting.iter().map(|w| w.kind).collect();
        assert_eq!(
            kinds,
            [
                WaitingKind::Question,
                WaitingKind::Deck,
                WaitingKind::Approval
            ]
        );
        assert_eq!(brief.waiting[0].detail.as_deref(), Some("Which one?"));
        assert_eq!(brief.waiting[0].title, "styrman · a title");
        assert_eq!(brief.waiting[1].deck.as_deref(), Some("open"));
        assert_eq!(brief.waiting[1].detail.as_deref(), Some("1 of 4 answered"));
        assert_eq!(brief.waiting[2].detail.as_deref(), Some("Run `cargo test`"));
    }

    fn checks(store: &mut Store, id: &SessionId, at: i64, state: ChecksState, summary: &str) {
        add(
            store,
            id,
            at,
            EventKind::Checks {
                brief: styr_core::checks::ChecksBrief {
                    run: format!("r{at}"),
                    state,
                    summary: summary.into(),
                    passed: None,
                    failed: None,
                    started_ms: at,
                    duration_ms: None,
                    inferred: false,
                    failure: None,
                    rehearsed: false,
                    by_command: None,
                },
            },
        );
    }

    #[test]
    fn broke_has_sessions_whose_latest_checks_fail() {
        let mut store = Store::open_in_memory().unwrap();
        let a = session(&mut store, "a", "/w/a");
        let b = session(&mut store, "b", "/w/b");
        // a: fails, then still running a new run: the failure stands.
        turn(&mut store, &a.id, 2000, TurnEndReason::EndTurn, "Done.");
        checks(&mut store, &a.id, 2002, ChecksState::Running, "Checking…");
        checks(&mut store, &a.id, 2003, ChecksState::Failed, "3 failing");
        checks(&mut store, &a.id, 2004, ChecksState::Running, "Checking…");
        // b: failed, then fixed.
        checks(&mut store, &b.id, 2010, ChecksState::Failed, "2 failing");
        checks(&mut store, &b.id, 2020, ChecksState::Passed, "9 tests pass");
        let x = Extras {
            sessions: vec![a.clone(), b],
            ..Default::default()
        };
        let brief = compute(&store, 1000, 5000, &x).unwrap();
        let fails: Vec<_> = brief
            .broke
            .iter()
            .filter(|b| b.kind == BrokeKind::ChecksFail)
            .collect();
        assert_eq!(fails.len(), 1);
        assert_eq!(fails[0].session.as_ref(), Some(&a.id));
        assert_eq!(
            fails[0].detail.as_deref(),
            Some("Claims done, tests fail: 3 failing")
        );
    }

    #[test]
    fn broke_has_failed_turns_dead_sessions_failed_checks_and_warnings() {
        let mut store = Store::open_in_memory().unwrap();
        let a = session(&mut store, "a", "/w/a");
        let b = session(&mut store, "b", "/w/b");
        let c = session(&mut store, "c", "/w/c");
        let d = session(&mut store, "d", "/w/d");
        turn(
            &mut store,
            &a.id,
            2000,
            TurnEndReason::Failed,
            "API error: overloaded",
        );
        // b dies mid-turn.
        add(
            &mut store,
            &b.id,
            2500,
            EventKind::TurnStarted { turn: None },
        );
        add(
            &mut store,
            &b.id,
            2600,
            EventKind::SessionEnded {
                reason: Some("the agent process exited".into()),
            },
        );
        // c quits while idle: fine.
        turn(&mut store, &c.id, 2700, TurnEndReason::EndTurn, "ok");
        add(
            &mut store,
            &c.id,
            2800,
            EventKind::SessionEnded {
                reason: Some("prompt_input_exit".into()),
            },
        );
        // d couldn't start.
        add(
            &mut store,
            &d.id,
            2900,
            EventKind::Error {
                message: "claude: not found".into(),
                fatal: true,
            },
        );
        add(
            &mut store,
            &d.id,
            2901,
            EventKind::SessionEnded {
                reason: Some("claude: not found".into()),
            },
        );
        let failed = AgentCheck {
            version: "2.3".into(),
            at_ms: 3000,
            ok: false,
            failures: vec!["its menu didn't read".into()],
            automatic: true,
        };
        let old = AgentCheck {
            at_ms: 10,
            ..failed.clone()
        };
        let line = super::super::agent_watch::check_line(AgentKind::Claude, &failed);
        let x = Extras {
            sessions: vec![a.clone(), b.clone(), c, d.clone()],
            checks: vec![(AgentKind::Claude, failed), (AgentKind::Codex, old)],
            warnings: vec![line, "Codex hooks need trust".into()],
            ..Default::default()
        };
        let brief = compute(&store, 1000, 5000, &x).unwrap();
        let got: Vec<_> = brief
            .broke
            .iter()
            .map(|b| {
                (
                    b.kind,
                    b.session.clone(),
                    b.detail.clone().unwrap_or_default(),
                )
            })
            .collect();
        assert_eq!(
            got,
            vec![
                (BrokeKind::AgentCheck, None, got[0].2.clone()),
                (
                    BrokeKind::SessionDied,
                    Some(d.id),
                    "claude: not found".into()
                ),
                (
                    BrokeKind::SessionDied,
                    Some(b.id),
                    "the agent process exited".into()
                ),
                (
                    BrokeKind::FailedTurn,
                    Some(a.id),
                    "API error: overloaded".into()
                ),
                (BrokeKind::Warning, None, "Codex hooks need trust".into()),
            ]
        );
        assert_eq!(brief.broke[0].title, "Claude Code 2.3 check failed");
    }

    #[test]
    fn default_span_is_since_last_look_else_16_hours_capped_at_3_days() {
        let now = 10 * 24 * 3600 * 1000;
        assert_eq!(default_since(Some(5), Some(7), now), now - MAX_SPAN_MS);
        assert_eq!(default_since(Some(now - 60), Some(now - 10), now), now - 60);
        assert_eq!(default_since(None, Some(now - 10), now), now - 10);
        assert_eq!(default_since(None, None, now), now - DEFAULT_SPAN_MS);
    }

    #[test]
    fn push_is_due_once_after_its_time_and_not_when_late() {
        let at = |h: u32, m: u32, day_ms: i64| crate::daemon::night::plan::next_local(h, m, day_ms);
        let base = at(0, 0, 1_800_000_000_000); // a local midnight
        let eight = base + 8 * 3600 * 1000;
        assert_eq!(push_due((8, 0), None, eight - 60_000), None);
        assert_eq!(push_due((8, 0), None, eight + 60_000), Some(eight));
        assert_eq!(push_due((8, 0), Some(eight), eight + 120_000), None);
        assert_eq!(
            push_due((8, 0), Some(eight - 24 * 3600 * 1000), eight + 60_000),
            Some(eight)
        );
        // The Mac slept through it: skip rather than push at noon.
        assert_eq!(push_due((8, 0), None, eight + 4 * 3600 * 1000), None);
    }

    #[test]
    fn brief_time_setting_and_push_only_with_something_in_it() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        assert_eq!(d.brief_time().unwrap(), None);
        assert!(d.set_brief_time("25:00").is_err());
        d.set_brief_time("7:05").unwrap();
        assert_eq!(d.brief_time().unwrap().as_deref(), Some("07:05"));
        // Set just now: today's slot, if passed, counts as handled.
        let now = super::super::now_ms();
        assert!(d.brief_push_now(now).is_none());
        // Tomorrow at 07:06: due, but nothing happened (warnings aside), so no push;
        // the slot is handled all the same.
        let next = crate::daemon::night::plan::next_local(7, 5, now) + 60_000;
        assert!(d.brief_push_now(next).is_none());
        assert_eq!(
            d.lock().store.meta(PUSHED_KEY).unwrap(),
            Some((next - 60_000).to_string())
        );
        d.set_brief_time("off").unwrap();
        assert_eq!(d.brief_time().unwrap(), None);
    }

    #[test]
    fn standing_warnings_alone_are_not_worth_a_push() {
        let mut b = MorningBrief::default();
        b.broke.push(BriefBroke {
            kind: BrokeKind::Warning,
            session: None,
            title: "Warning".into(),
            detail: None,
            at_ms: 0,
        });
        assert!(!worth_pushing(&b));
        b.broke[0].kind = BrokeKind::FailedTurn;
        assert!(worth_pushing(&b));
        let n = notification(&b);
        assert_eq!(
            (n.title.as_str(), n.body.as_str()),
            ("Morning brief", "1 broke")
        );
        assert_eq!(n.category, Some("BRIEF"));
    }

    #[test]
    fn a_job_run_that_changed_nothing_is_not_worth_a_push() {
        let run = |outcome| styr_core::jobs::JobRun {
            outcome,
            ..serde_json::from_value(serde_json::json!({
                "id": "r", "repo": "/r", "repo_name": "r", "job": "j", "agent": "claude",
                "trigger": "schedule", "outcome": "no_change", "started_ms": 0
            }))
            .unwrap()
        };
        let mut b = MorningBrief::default();
        b.jobs.push(run(JobOutcome::NoChange));
        assert!(!worth_pushing(&b));
        b.jobs.push(run(JobOutcome::Failed));
        assert!(worth_pushing(&b));
    }

    #[test]
    fn one_line_takes_the_first_line_and_trims() {
        assert_eq!(one_line("\n\n# Title\nbody").as_deref(), Some("Title"));
        assert_eq!(one_line("  ").as_deref(), None);
        let long = "x".repeat(300);
        let l = one_line(&long).unwrap();
        assert_eq!(l.chars().count(), MAX_LINE);
        assert!(l.ends_with('…'));
    }
}
