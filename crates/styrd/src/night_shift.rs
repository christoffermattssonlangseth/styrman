//! Night shift: the owner's ordered goal list, taken by the live Lead one at a
//! time at night while the weekly usage pace shows room to spare. The Lead runs
//! each goal with its Goal mode loop (build, other-family review, one fix round,
//! checks; docs/lead.md). Night runs (`night.rs`) try things out; this finishes
//! chosen goals. Off until the owner turns it on, and it never merges or installs.

use super::night::plan::{clock, next_local};
use super::{BusMsg, Daemon, now_ms};
use crate::store::Store;
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use styr_core::SessionStatus;
use styr_core::budget::Budget;
use styr_core::ids::{DeviceId, SessionId};
use styr_core::ipc::SessionRole;
use styr_core::morning::BriefShift;
use styr_core::nightshift::{ShiftGoal, ShiftRequest, ShiftSettings, ShiftState, ShiftStatus};
use styr_core::phone::GoalBudget;
use styr_core::size::TaskSize;

const KEY: &str = "night_shift";
pub(crate) const DEVICE: &str = "night-shift";
const MAX_GOAL_CHARS: usize = 4000;
const MAX_REPORT_CHARS: usize = 2000;
const MAX_QUEUED: usize = 20;
/// Kept after they finish (the oldest reviewed ones go first).
const MAX_FINISHED: usize = 30;
/// No more goals start while this many finished ones are waiting for the owner.
const UNREVIEWED_LIMIT: usize = 2;
/// The Lead must have been quiet this long.
const IDLE_MS: i64 = 10 * 60 * 1000;
const WEEK_MS: i64 = 7 * 24 * 3600 * 1000;
/// Always leave this much of the week for the owner's own days.
const WEEKLY_CEILING: f64 = 0.80;
/// How far usage must be behind an even weekly pace.
const PACE_MARGIN: f64 = 0.05;
const SHORT_CEILING: f64 = 0.50;
const USAGE_MAX_AGE_MS: i64 = 12 * 3600 * 1000;

#[derive(Default, Serialize, Deserialize)]
#[serde(default)]
struct Book {
    settings: ShiftSettings,
    goals: Vec<ShiftGoal>,
    run: Option<Run>,
}

/// What the running goal needs to be stopped and cleaned up.
#[derive(Clone, Serialize, Deserialize)]
struct Run {
    goal: String,
    lead: SessionId,
    deadline_ms: i64,
    /// The Lead's spend when the goal started, and the goal's cap on top of it.
    start_cents: f64,
    cap_cents: i64,
    /// The Lead's budget before this goal, put back afterwards.
    previous: Option<GoalBudget>,
}

fn load(store: &Store) -> Result<Book> {
    Ok(match store.meta(KEY)? {
        Some(json) => serde_json::from_str(&json).context("reading the night shift list")?,
        None => Book::default(),
    })
}

fn save(store: &mut Store, book: &Book) -> Result<()> {
    store.set_meta(KEY, &serde_json::to_string(book)?)
}

/// Goals that ran since `since_ms`, are running, or haven't been looked at.
pub(super) fn brief_goals(store: &Store, since_ms: i64) -> Result<Vec<BriefShift>> {
    Ok(load(store)?
        .goals
        .into_iter()
        .filter(|g| match g.state {
            ShiftState::Queued => false,
            ShiftState::Running => true,
            _ => !g.reviewed || g.ended_ms.is_some_and(|t| t > since_ms),
        })
        .map(|g| BriefShift {
            goal: g
                .text
                .lines()
                .next()
                .unwrap_or_default()
                .chars()
                .take(140)
                .collect(),
            id: g.id,
            state: g.state,
            report: g.report,
            finished_ms: g.ended_ms,
        })
        .collect())
}

pub(super) fn mark_reviewed(store: &mut Store) -> Result<()> {
    let mut book = load(store)?;
    let mut changed = false;
    for goal in &mut book.goals {
        if goal.state.finished() && !goal.reviewed {
            goal.reviewed = true;
            changed = true;
        }
    }
    if changed {
        save(store, &book)?;
    }
    Ok(())
}

/// When the window holding `now` closes; None outside it.
fn window_end(settings: &ShiftSettings, now: i64) -> Result<Option<i64>> {
    let (h, m) = clock(&settings.from)?;
    let (end_h, end_m) = clock(&settings.until)?;
    let start = next_local(h, m, now - 24 * 3600 * 1000);
    let end = next_local(end_h, end_m, start);
    Ok((start <= now && now < end).then_some(end))
}

/// Whether the weekly pace leaves room: both the builder's and the reviewer's
/// family, since every goal gets a cross-family review.
fn room_to_spare(budget: &Budget, now: i64) -> Result<(), String> {
    for name in ["claude", "codex"] {
        let agent = budget
            .agents
            .iter()
            .find(|a| a.agent == name)
            .ok_or_else(|| format!("no usage reading for {name}"))?;
        if agent.out.as_ref().is_some_and(|out| out.active(now)) {
            return Err(format!("{name} is at its usage limit"));
        }
        let weekly = agent
            .windows
            .iter()
            .find(|w| w.kind == "weekly")
            .ok_or_else(|| format!("no weekly usage reading for {name}"))?;
        let reset = weekly
            .resets_at_ms
            .filter(|&reset| reset > now && reset - now <= WEEK_MS)
            .ok_or_else(|| format!("{name}'s weekly reset time is unknown"))?;
        if now - weekly.observed_at_ms > USAGE_MAX_AGE_MS {
            return Err(format!("{name}'s usage reading is too old"));
        }
        let elapsed = 1.0 - (reset - now) as f64 / WEEK_MS as f64;
        let limit = (elapsed - PACE_MARGIN).min(WEEKLY_CEILING);
        if weekly.used_fraction > limit {
            return Err(format!(
                "{name} has used {:.0}% of the week; the night shift needs {:.0}% or less now",
                weekly.used_fraction * 100.0,
                limit.max(0.0) * 100.0
            ));
        }
        if agent
            .windows
            .iter()
            .any(|w| w.kind == "5h" && w.at(now).used_fraction > SHORT_CEILING)
        {
            return Err(format!("{name}'s 5-hour window is more than half used"));
        }
    }
    Ok(())
}

fn message(goal: &ShiftGoal, cap_cents: i64, until: &str) -> String {
    let ShiftGoal { id, text, .. } = goal;
    format!(
        "Take this goal: {text}\n\n\
         Night shift goal {id}: nobody is awake. Budget: at most ${}.{:02}. Stop by {until}. \
         Run the full Goal mode loop: build, a read-only review by the other agent family, one fix \
         round, then the repo's required checks. Ask no questions; make reasonable choices and note \
         them. Never push, merge, install or change settings, and don't wait on an approval or a \
         reserve card: report failed instead. The Goal Brief and its budget are already recorded; \
         don't run `styr goal adopt`.\n\
         When finished: `styr night shift done {id} \"<what changed, check results, what is left \
         for the owner>\"`. If you can't finish: `styr night shift failed {id} \"<why>\"`.",
        cap_cents / 100,
        cap_cents % 100,
    )
}

impl Daemon {
    fn shift_edit<T>(&self, edit: impl FnOnce(&mut Book) -> Result<T>) -> Result<T> {
        let mut g = self.lock();
        let mut book = load(&g.store)?;
        let out = edit(&mut book)?;
        save(&mut g.store, &book)?;
        Ok(out)
    }

    fn shift_book(&self) -> Result<Book> {
        load(&self.lock().store)
    }

    /// The Lead that would take the next goal, or why none starts now.
    fn shift_blocker(&self, book: &Book, now: i64) -> Result<std::result::Result<SessionId, String>> {
        if !book.settings.enabled {
            return Ok(Err("the night shift is off".into()));
        }
        if book.run.is_some() {
            return Ok(Err("a goal is running".into()));
        }
        if !book.goals.iter().any(|g| g.state == ShiftState::Queued) {
            return Ok(Err("no goals are queued".into()));
        }
        let unseen = book
            .goals
            .iter()
            .filter(|g| g.state.finished() && !g.reviewed)
            .count();
        if unseen >= UNREVIEWED_LIMIT {
            return Ok(Err(format!(
                "{unseen} finished goals wait for you (open the morning brief, or `styr night shift seen`)"
            )));
        }
        if window_end(&book.settings, now)?.is_none() {
            return Ok(Err(format!(
                "goals start between {} and {}",
                book.settings.from, book.settings.until
            )));
        }
        let Some(lead) = self.live_lead()? else {
            return Ok(Err("no live Lead session (`styr lead`)".into()));
        };
        let sessions = self.summaries(false)?;
        let idle = sessions.iter().any(|s| {
            s.id == lead && s.status == SessionStatus::Waiting && now - s.updated_ms >= IDLE_MS
        });
        let helpers = sessions.iter().any(|s| {
            s.helper_of.as_ref() == Some(&lead)
                && matches!(
                    s.status,
                    SessionStatus::Working | SessionStatus::NeedsApproval
                )
        });
        if !idle || helpers || self.has_pending_prompt_work(&lead) || self.long_session_busy(&lead) {
            return Ok(Err("the Lead is busy".into()));
        }
        if let Err(why) = room_to_spare(&self.budget(), now) {
            return Ok(Err(why));
        }
        Ok(Ok(lead))
    }

    pub(super) fn night_shift_tick(&self, now: i64) -> Result<()> {
        let book = self.shift_book()?;
        if let Some(run) = &book.run {
            return self.night_shift_watch(run, now);
        }
        let Ok(lead) = self.shift_blocker(&book, now)? else {
            return Ok(());
        };
        let deadline_ms = window_end(&book.settings, now)?.context("outside the night window")?;
        let spend = self.goal_spend(&lead)?;
        let start_cents = spend.estimated_usd.unwrap_or_default() * 100.0;
        let previous = self.lock().store.goal_budget(&lead)?;
        let defaults = self.configure_goal_budget(None)?;
        let claimed = self.shift_edit(|book| {
            if !book.settings.enabled || book.run.is_some() {
                return Ok(None);
            }
            let Some(goal) = book
                .goals
                .iter_mut()
                .find(|g| g.state == ShiftState::Queued)
            else {
                return Ok(None);
            };
            goal.state = ShiftState::Running;
            goal.started_ms = Some(now);
            let cap_cents = goal.limit_cents.unwrap_or_else(|| defaults.limit(goal.size));
            let goal = goal.clone();
            book.run = Some(Run {
                goal: goal.id.clone(),
                lead: lead.clone(),
                deadline_ms,
                start_cents,
                cap_cents,
                previous,
            });
            Ok(Some((goal, cap_cents, book.settings.until.clone())))
        })?;
        let Some((goal, cap_cents, until)) = claimed else {
            return Ok(());
        };
        let sent = (|| {
            {
                let mut g = self.lock();
                g.store
                    .set_brief(&lead, &format!("Night shift: {}", goal.text), now)?;
                // The budget counts the Lead's whole spend, so the cap goes on top.
                g.store.write_goal_budget(
                    &lead,
                    GoalBudget {
                        limit_cents: Some(start_cents.ceil() as i64 + cap_cents),
                        reserve_percent: 0,
                    },
                )?;
            }
            let _ = self.bus.send(BusMsg::BriefsChanged);
            self.send_phone_prompt(
                &lead,
                &message(&goal, cap_cents, &until),
                DeviceId::from(DEVICE),
                Some(format!("night-shift-{}", goal.id)),
                false,
            )
        })();
        if let Err(error) = sent {
            self.shift_edit(|book| {
                book.run = None;
                if let Some(g) = book.goals.iter_mut().find(|g| g.id == goal.id) {
                    g.state = ShiftState::Queued;
                    g.started_ms = None;
                }
                Ok(())
            })?;
            self.restore_budget(&lead, previous)?;
            return Err(error.context("giving the Lead its night shift goal"));
        }
        Ok(())
    }

    /// Stop the running goal at its stop time or cap, or when its Lead is gone.
    fn night_shift_watch(&self, run: &Run, now: i64) -> Result<()> {
        let lead = self.fresh_successor(&run.lead);
        if !self
            .summaries(false)?
            .iter()
            .any(|s| s.id == lead && s.status != SessionStatus::Done)
        {
            return self.shift_finish(&run.goal, ShiftState::Failed, "The Lead session ended.");
        }
        let spend = self.goal_spend(&lead)?;
        let spent = spend.estimated_usd.unwrap_or_default() * 100.0 - run.start_cents;
        let why = if now >= run.deadline_ms {
            "Reached the stop time."
        } else if spent >= run.cap_cents as f64 {
            "Reached the dollar cap."
        } else if spend.has_unpriced_models {
            "Stopped: some usage has no price, so the dollar cap can't be checked."
        } else {
            return Ok(());
        };
        self.shift_finish(&run.goal, ShiftState::Stopped, why)?;
        let text = format!(
            "Night shift goal {} stops now. {why} Start nothing new, tell your helpers to stop, \
             leave the work where it is and end your turn.",
            run.goal
        );
        self.send_phone_prompt(
            &lead,
            &text,
            DeviceId::from(DEVICE),
            Some(format!("night-shift-stop-{}", run.goal)),
            false,
        )?;
        Ok(())
    }

    fn restore_budget(&self, lead: &SessionId, previous: Option<GoalBudget>) -> Result<()> {
        self.lock().store.write_goal_budget(
            lead,
            previous.unwrap_or(GoalBudget {
                limit_cents: None,
                reserve_percent: GoalBudget::DEFAULT_RESERVE_PERCENT,
            }),
        )?;
        let _ = self.bus.send(BusMsg::BriefsChanged);
        Ok(())
    }

    fn shift_finish(&self, id: &str, state: ShiftState, report: &str) -> Result<()> {
        let report: String = report.trim().chars().take(MAX_REPORT_CHARS).collect();
        let run = self.shift_edit(|book| {
            let goal = book
                .goals
                .iter_mut()
                .find(|g| g.id == id)
                .with_context(|| format!("no night shift goal {id}"))?;
            match goal.state {
                ShiftState::Running => {
                    goal.state = state;
                    goal.ended_ms = Some(now_ms());
                    goal.report = Some(report);
                }
                // The Lead's last word on a goal that was stopped under it.
                ShiftState::Stopped => {
                    let why = goal.report.take().unwrap_or_default();
                    goal.report = Some(format!("{why} {report}").trim().to_owned());
                }
                other => bail!("that goal is {}, not running", other.word()),
            }
            Ok(book.run.take_if(|r| r.goal == id))
        })?;
        if let Some(run) = run {
            let lead = self.fresh_successor(&run.lead);
            if let Err(error) = self.restore_budget(&lead, run.previous) {
                tracing::warn!(%error, "could not restore the Lead's goal budget");
            }
        }
        Ok(())
    }

    /// Changes need the owner's own terminal: a queued goal is run as the
    /// owner's instruction. Only a report may also come from the Lead.
    pub(super) fn night_shift_request(
        &self,
        request: ShiftRequest,
        peer_pid: Option<u32>,
        launch_id: Option<&str>,
    ) -> Result<ShiftStatus> {
        match request {
            ShiftRequest::List => {}
            ref report_request @ (ShiftRequest::Done { .. } | ShiftRequest::Failed { .. }) => {
                if !self.caller_is_owner(peer_pid) {
                    let caller = self.local_caller(peer_pid, launch_id);
                    let session = caller
                        .launch()?
                        .and_then(|launch| self.session_of_launch(launch));
                    ensure!(
                        session.is_some_and(|s| s.role == Some(SessionRole::Lead)),
                        "only the Lead or the owner can report a night shift goal"
                    );
                }
                match report_request {
                    ShiftRequest::Done { id, report } => {
                        self.shift_finish(id, ShiftState::Done, report)?
                    }
                    ShiftRequest::Failed { id, report } => {
                        self.shift_finish(id, ShiftState::Failed, report)?
                    }
                    _ => unreachable!(),
                }
            }
            change => {
                ensure!(
                    self.caller_is_owner(peer_pid),
                    "Only the owner can do this from their own terminal."
                );
                self.shift_change(change)?;
            }
        }
        self.night_shift_status(now_ms())
    }

    fn shift_change(&self, change: ShiftRequest) -> Result<()> {
        match change {
            ShiftRequest::Add {
                text,
                size,
                limit_cents,
            } => self.night_shift_add(&text, size, limit_cents),
            ShiftRequest::Remove { id } => self.shift_edit(|book| {
                let at = book
                    .goals
                    .iter()
                    .position(|g| g.id == id)
                    .with_context(|| format!("no night shift goal {id}"))?;
                ensure!(
                    book.goals[at].state != ShiftState::Running,
                    "that goal is running"
                );
                book.goals.remove(at);
                Ok(())
            }),
            ShiftRequest::Move { id, position } => self.shift_edit(|book| {
                let at = book
                    .goals
                    .iter()
                    .position(|g| g.id == id && g.state == ShiftState::Queued)
                    .with_context(|| format!("no queued night shift goal {id}"))?;
                let goal = book.goals.remove(at);
                let to = book
                    .goals
                    .iter()
                    .enumerate()
                    .filter(|(_, g)| g.state == ShiftState::Queued)
                    .nth(position.saturating_sub(1))
                    .map_or(book.goals.len(), |(i, _)| i);
                book.goals.insert(to, goal);
                Ok(())
            }),
            ShiftRequest::On { from, until } => self.shift_edit(|book| {
                for (new, slot) in [
                    (from, &mut book.settings.from),
                    (until, &mut book.settings.until),
                ] {
                    if let Some(time) = new {
                        let (h, m) = clock(&time)?;
                        *slot = format!("{h:02}:{m:02}");
                    }
                }
                book.settings.enabled = true;
                Ok(())
            }),
            ShiftRequest::Off => self.shift_edit(|book| {
                book.settings.enabled = false;
                Ok(())
            }),
            ShiftRequest::Seen => mark_reviewed(&mut self.lock().store),
            ShiftRequest::List | ShiftRequest::Done { .. } | ShiftRequest::Failed { .. } => {
                bail!("not a change to the list")
            }
        }
    }

    fn night_shift_add(&self, text: &str, size: TaskSize, limit_cents: Option<i64>) -> Result<()> {
        let text = text.trim();
        ensure!(!text.is_empty(), "the goal is empty");
        ensure!(
            text.chars().count() <= MAX_GOAL_CHARS,
            "the goal is too long (maximum {MAX_GOAL_CHARS} characters)"
        );
        ensure!(
            !crate::prompts::has_terminal_controls(text),
            "the goal has terminal control characters"
        );
        ensure!(
            limit_cents.is_none_or(|c| c > 0),
            "Enter a positive goal limit."
        );
        self.shift_edit(|book| {
            ensure!(
                book.goals
                    .iter()
                    .filter(|g| g.state == ShiftState::Queued)
                    .count()
                    < MAX_QUEUED,
                "the list is full ({MAX_QUEUED} goals)"
            );
            while book.goals.iter().filter(|g| g.state.finished()).count() > MAX_FINISHED {
                let Some(at) = book
                    .goals
                    .iter()
                    .position(|g| g.state.finished() && g.reviewed)
                else {
                    break;
                };
                book.goals.remove(at);
            }
            book.goals.push(ShiftGoal {
                id: ulid::Ulid::generate().to_string(),
                text: text.to_owned(),
                size,
                limit_cents,
                state: ShiftState::Queued,
                added_ms: now_ms(),
                started_ms: None,
                ended_ms: None,
                report: None,
                reviewed: false,
            });
            Ok(())
        })
    }

    fn night_shift_status(&self, now: i64) -> Result<ShiftStatus> {
        let book = self.shift_book()?;
        let waiting = self.shift_blocker(&book, now)?.err();
        Ok(ShiftStatus {
            settings: book.settings,
            goals: book.goals,
            waiting,
        })
    }
}

pub(crate) async fn run(daemon: Arc<Daemon>, mut stop: tokio::sync::watch::Receiver<bool>) {
    let mut tick = tokio::time::interval(Duration::from_secs(60));
    loop {
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return,
            _ = tick.tick() => {}
        }
        let d = daemon.clone();
        let _ = tokio::task::spawn_blocking(move || {
            // Nothing to do, and no usage files to read, until it's used.
            let idle = d
                .shift_book()
                .map(|book| !book.settings.enabled && book.run.is_none());
            if matches!(idle, Ok(true)) {
                return;
            }
            if let Err(e) = d.night_shift_tick(now_ms()) {
                tracing::warn!("night shift: {e:#}");
            }
        })
        .await;
    }
}

#[cfg(test)]
#[path = "night_shift_tests.rs"]
mod tests;
