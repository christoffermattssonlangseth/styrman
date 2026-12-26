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
use styr_core::checks::{ChecksFreshness, ChecksState};
use styr_core::ids::{DeviceId, SessionId};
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
    /// The Lead each started goal was given to: only that one may report it.
    assigned: std::collections::BTreeMap<String, SessionId>,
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
    /// The Lead's budget and Goal Brief before this goal, put back afterwards.
    previous: Option<GoalBudget>,
    #[serde(default)]
    previous_brief: Option<String>,
    /// The goal prompt is saved for delivery; until then a restart sends it again.
    #[serde(default)]
    sent: bool,
}

/// Commands the night shift never runs, whatever the Lead's own rules allow.
/// A check of the command's words, not a sandbox.
fn forbidden_command(command: &str) -> Option<&'static str> {
    let plain = command.replace(['"', '\'', '\\'], "");
    for segment in plain.split([';', '&', '|', '\n', '(', ')', '`', '{', '}']) {
        let words: Vec<&str> = segment.split_whitespace().collect();
        for (i, word) in words.iter().enumerate() {
            let rest = &words[i + 1..];
            // The first words that aren't flags, git's `-C dir` and `-c k=v` skipped.
            let mut args = vec![];
            let mut skip = false;
            for w in rest {
                if std::mem::take(&mut skip) {
                } else if matches!(*w, "-C" | "-c" | "--git-dir" | "--work-tree" | "-R") {
                    skip = true;
                } else if !w.starts_with('-') {
                    args.push(*w);
                }
            }
            let first = args.first().copied().unwrap_or_default();
            let second = args.get(1).copied().unwrap_or_default();
            let installs = |list: &[&str]| list.contains(&first);
            let system_path = || {
                rest.iter().any(|w| {
                    ["/Applications", ".cargo/bin", "/usr/local", "/opt/homebrew", "LaunchAgents"]
                        .iter()
                        .any(|p| w.contains(p))
                })
            };
            let refused = match word.rsplit('/').next().unwrap_or(word) {
                "git" if matches!(first, "push" | "send-pack") => Some("push"),
                "git" if matches!(first, "merge" | "pull" | "rebase" | "update-ref") => {
                    Some("merge")
                }
                "gh" if first == "pr" && second == "merge" => Some("merge"),
                "gh" if first == "release" => Some("publish a release"),
                "cargo" if installs(&["install", "publish"]) => Some("install"),
                "brew" if installs(&["install", "upgrade", "reinstall"]) => Some("install"),
                "npm" | "pnpm" | "yarn"
                    if installs(&["publish"])
                        || rest.iter().any(|w| matches!(*w, "-g" | "--global" | "global")) =>
                {
                    Some("install")
                }
                "make" | "xcodebuild" if args.contains(&"install") => Some("install"),
                "devicectl" if args.contains(&"install") => Some("install"),
                "styr" if first == "service" => Some("install"),
                "launchctl" => Some("change services"),
                "cp" | "mv" | "rm" | "ln" | "ditto" | "rsync" | "install" if system_path() => {
                    Some("install")
                }
                name if name.starts_with("install") && name.ends_with(".sh") => Some("install"),
                _ => None,
            };
            if refused.is_some() {
                return refused;
            }
        }
    }
    None
}

/// What a stopped goal's sessions may still do: hand back and report.
fn winding_down_command(command: &str) -> bool {
    !command.contains([';', '&', '|', '\n', '`', '$', '>', '<'])
        && ["styr night shift ", "styr end ", "styr work "]
            .iter()
            .any(|p| command.trim_start().starts_with(p))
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

/// Marks finished goals as seen by the owner: those listed, or all (None).
pub(super) fn mark_reviewed(store: &mut Store, shown: Option<&[String]>) -> Result<()> {
    let mut book = load(store)?;
    let mut changed = false;
    for goal in &mut book.goals {
        if goal.state.finished() && !goal.reviewed && shown.is_none_or(|ids| ids.contains(&goal.id))
        {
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

/// Why a running goal must stop for the owner's share of the week.
fn over_reserve(budget: &Budget, now: i64) -> Option<String> {
    for name in ["claude", "codex"] {
        let Some(agent) = budget.agents.iter().find(|a| a.agent == name) else {
            return Some(format!("Stopped: no usage reading for {name}."));
        };
        if agent.out.as_ref().is_some_and(|out| out.active(now)) {
            return Some(format!("Stopped: {name} is at its usage limit."));
        }
        match agent.windows.iter().find(|w| w.kind == "weekly") {
            Some(w) if now - w.observed_at_ms <= USAGE_MAX_AGE_MS => {
                if w.at(now).used_fraction >= WEEKLY_CEILING {
                    return Some(format!("Reached your share of {name}'s week."));
                }
            }
            _ => return Some(format!("Stopped: {name}'s weekly usage can't be checked.")),
        }
    }
    None
}

fn message(goal: &ShiftGoal, cap_cents: i64, until: &str) -> String {
    let ShiftGoal { id, text, .. } = goal;
    format!(
        "Take this goal: {text}\n\n\
         Night shift goal {id}: nobody is awake. Budget: at most ${}.{:02}. Stop by {until}. \
         Run the full Goal mode loop: build, a read-only review by the other agent family, one fix \
         round, then the repo's required checks, run with `styr checks run` in the finished worktree. Ask no questions; make reasonable choices and note \
         them. Never push, merge, install or change settings, and don't wait on an approval or a \
         reserve card: report failed instead. The Goal Brief and its budget are already recorded; \
         don't run `styr goal adopt`.\n\
         When finished, from that worktree: `styr night shift done {id} \"<what changed, check \
         results, what is left for the owner>\" --review <reviewer session id>`. It is refused \
         without that review and passing checks. If you can't finish: `styr night shift failed {id} \"<why>\"`.",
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
        if let Some(until) = self.workload.quiet_until_at(now) {
            return Ok(Err(format!(
                "quiet hours on this Mac until {until}: night goals belong on the work Mac"
            )));
        }
        if let Some(run) = &book.run {
            let running = book
                .goals
                .iter()
                .any(|g| g.id == run.goal && g.state == ShiftState::Running);
            return Ok(Err(if running {
                "a goal is running".into()
            } else {
                "the last goal's sessions haven't gone quiet yet".into()
            }));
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
            return self.night_shift_watch(&book, run, now);
        }
        let Ok(lead) = self.shift_blocker(&book, now)? else {
            return Ok(());
        };
        let deadline_ms = window_end(&book.settings, now)?.context("outside the night window")?;
        let spend = self.goal_spend(&lead)?;
        let start_cents = spend.estimated_usd.unwrap_or_default() * 100.0;
        let (previous, previous_brief) = {
            let g = self.lock();
            let brief = g.store.brief_revision(&lead)?.map(|(text, _)| text);
            (g.store.goal_budget(&lead)?, brief)
        };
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
            book.assigned.insert(goal.id.clone(), lead.clone());
            let ids: Vec<_> = book.goals.iter().map(|g| g.id.clone()).collect();
            book.assigned.retain(|id, _| ids.contains(id));
            book.run = Some(Run {
                goal: goal.id.clone(),
                lead: lead.clone(),
                deadline_ms,
                start_cents,
                cap_cents,
                previous,
                previous_brief: previous_brief.clone(),
                sent: false,
            });
            Ok(Some(goal))
        })?;
        let Some(goal) = claimed else {
            return Ok(());
        };
        if let Err(error) = self.shift_send(&goal, now) {
            let run = self.shift_book()?.run;
            if let Some(run) = run {
                self.shift_restore(&run)?;
            }
            self.shift_edit(|book| {
                book.run = None;
                if let Some(g) = book.goals.iter_mut().find(|g| g.id == goal.id) {
                    g.state = ShiftState::Queued;
                    g.started_ms = None;
                }
                Ok(())
            })?;
            return Err(error.context("giving the Lead its night shift goal"));
        }
        Ok(())
    }

    /// Record the goal as the Lead's brief and budget and send it. Safe to repeat:
    /// a prompt already saved under this id isn't sent twice.
    fn shift_send(&self, goal: &ShiftGoal, now: i64) -> Result<()> {
        let book = self.shift_book()?;
        let run = book.run.context("no night shift run")?;
        let lead = self.fresh_successor(&run.lead);
        let prompt = format!("night-shift-{}", goal.id);
        let saved = self.lock().store.has_queued_prompt(&lead, &prompt)?;
        if !saved {
            {
                let mut g = self.lock();
                g.store
                    .set_brief(&lead, &format!("Night shift: {}", goal.text), now)?;
                // The budget counts the Lead's whole spend, so the cap goes on top.
                g.store.write_goal_budget(
                    &lead,
                    GoalBudget {
                        limit_cents: Some(run.start_cents.ceil() as i64 + run.cap_cents),
                        reserve_percent: 0,
                    },
                )?;
            }
            let _ = self.bus.send(BusMsg::BriefsChanged);
            self.send_phone_prompt(
                &lead,
                &message(goal, run.cap_cents, &book.settings.until),
                DeviceId::from(DEVICE),
                Some(prompt),
                false,
            )?;
        }
        self.shift_edit(|book| {
            if let Some(r) = book.run.as_mut().filter(|r| r.goal == goal.id) {
                r.sent = true;
            }
            Ok(())
        })
    }

    /// Why the running goal must stop now: its time, cap or the weekly reserve.
    fn shift_stop_reason(&self, run: &Run, now: i64) -> Result<Option<String>> {
        if now >= run.deadline_ms {
            return Ok(Some("Reached the stop time.".into()));
        }
        let spend = self.goal_spend(&self.fresh_successor(&run.lead))?;
        let spent = spend.estimated_usd.unwrap_or_default() * 100.0 - run.start_cents;
        if spent >= run.cap_cents as f64 {
            return Ok(Some("Reached the dollar cap.".into()));
        }
        if spend.has_unpriced_models {
            return Ok(Some(
                "Stopped: some usage has no price, so the dollar cap can't be checked.".into(),
            ));
        }
        Ok(over_reserve(&self.budget(), now))
    }

    /// Follow the run: resend after a restart, stop it at its limits, and clean up
    /// once its sessions are quiet.
    fn night_shift_watch(&self, book: &Book, run: &Run, now: i64) -> Result<()> {
        let lead = self.fresh_successor(&run.lead);
        let goal = book.goals.iter().find(|g| g.id == run.goal);
        if let Some(goal) = goal.filter(|g| g.state == ShiftState::Running) {
            if !self
                .summaries(false)?
                .iter()
                .any(|s| s.id == lead && s.status != SessionStatus::Done)
            {
                self.shift_finish(&run.goal, ShiftState::Failed, "The Lead session ended.")?;
            } else if let Some(why) = self.shift_stop_reason(run, now)? {
                return self.shift_stop(run, &why);
            } else if !run.sent {
                // After a restart in quiet hours: no model work on this Mac until morning.
                if self.workload.quiet_until_at(now).is_some() {
                    return Ok(());
                }
                return self.shift_send(goal, now);
            }
        }
        self.shift_cleanup()
    }

    /// Stop the running goal. The run stays tracked, with its temporary budget,
    /// until the Lead and helpers are quiet; meanwhile they can only hand back.
    fn shift_stop(&self, run: &Run, why: &str) -> Result<()> {
        let lead = self.fresh_successor(&run.lead);
        // A goal prompt still waiting must not arrive later.
        self.cancel_queued_prompt(&lead, &format!("night-shift-{}", run.goal))?;
        let text = format!(
            "Night shift goal {} stops now. {why} Start nothing new, tell your helpers to stop, \
             leave the work where it is and end your turn.",
            run.goal
        );
        if run.sent
            && let Err(error) = self.send_phone_prompt(
                &lead,
                &text,
                DeviceId::from(DEVICE),
                Some(format!("night-shift-stop-{}", run.goal)),
                false,
            )
        {
            tracing::warn!(%error, "could not tell the Lead to stop");
        }
        self.shift_finish(&run.goal, ShiftState::Stopped, why)
    }

    /// Restore the Lead's brief and budget and forget a finished run, once its
    /// sessions are quiet. A crash in between just repeats this.
    fn shift_cleanup(&self) -> Result<()> {
        let book = self.shift_book()?;
        let Some(run) = book.run else { return Ok(()) };
        if book
            .goals
            .iter()
            .any(|g| g.id == run.goal && g.state == ShiftState::Running)
        {
            return Ok(());
        }
        let lead = self.fresh_successor(&run.lead);
        let busy = self.summaries(false)?.iter().any(|s| {
            (s.id == lead || s.helper_of.as_ref() == Some(&lead))
                && matches!(
                    s.status,
                    SessionStatus::Working | SessionStatus::NeedsApproval
                )
        });
        if busy {
            return Ok(());
        }
        self.shift_restore(&run)?;
        self.shift_edit(|book| {
            book.run.take_if(|r| r.goal == run.goal);
            Ok(())
        })
    }

    fn shift_restore(&self, run: &Run) -> Result<()> {
        let lead = self.fresh_successor(&run.lead);
        {
            let mut g = self.lock();
            g.store.write_goal_budget(
                &lead,
                run.previous.unwrap_or(GoalBudget {
                    limit_cents: None,
                    reserve_percent: GoalBudget::DEFAULT_RESERVE_PERCENT,
                }),
            )?;
            if let Some(brief) = &run.previous_brief {
                g.store.set_brief(&lead, brief, now_ms())?;
            }
        }
        let _ = self.bus.send(BusMsg::BriefsChanged);
        Ok(())
    }

    fn shift_finish(&self, id: &str, state: ShiftState, report: &str) -> Result<()> {
        let report: String = report.trim().chars().take(MAX_REPORT_CHARS).collect();
        self.shift_edit(|book| {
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
            Ok(())
        })?;
        self.shift_cleanup()
    }

    /// The run `session` works for: its Lead or one of the Lead's helpers.
    fn shift_run_of(&self, session: &SessionId) -> Result<Option<(Run, ShiftState)>> {
        let book = self.shift_book()?;
        let Some(run) = book.run else { return Ok(None) };
        let lead = self.fresh_successor(&run.lead);
        let mut at = Some(session.clone());
        for _ in 0..8 {
            let Some(id) = at else { break };
            if id == lead {
                let state = book
                    .goals
                    .iter()
                    .find(|g| g.id == run.goal)
                    .map_or(ShiftState::Stopped, |g| g.state);
                return Ok(Some((run, state)));
            }
            at = self.helper_of(&id);
        }
        Ok(None)
    }

    /// Why a night shift session may not run this tool: merges and installs
    /// never, and nothing but handing back once its goal is stopped.
    pub(super) fn night_shift_refusal(
        &self,
        session: &SessionId,
        tool: &str,
        input: &serde_json::Value,
    ) -> Result<Option<String>> {
        let Some((run, state)) = self.shift_run_of(session)? else {
            return Ok(None);
        };
        let command = ["command", "cmd", "CommandLine"]
            .iter()
            .find_map(|key| match &input[*key] {
                serde_json::Value::String(s) => Some(s.clone()),
                serde_json::Value::Array(words) => Some(
                    words
                        .iter()
                        .filter_map(|w| w.as_str())
                        .collect::<Vec<_>>()
                        .join(" "),
                ),
                _ => None,
            });
        let past_stop = state == ShiftState::Stopped
            || (state == ShiftState::Running && now_ms() >= run.deadline_ms);
        if past_stop && !command.as_deref().is_some_and(winding_down_command) {
            return Ok(Some(
                "The night shift goal has stopped. Start nothing more and end your turn.".into(),
            ));
        }
        let name = tool.to_ascii_lowercase();
        let refused = command
            .as_deref()
            .and_then(forbidden_command)
            .or_else(|| (name.starts_with("mcp__") && name.contains("merge")).then_some("merge"));
        Ok(refused.map(|what| {
            format!("The night shift never does this ({what}). Leave it for the owner.")
        }))
    }

    /// Helpers start only while the running goal is within its limits.
    pub(super) fn night_shift_admit(&self, lead: &SessionId) -> Result<()> {
        let Some((run, state)) = self.shift_run_of(lead)? else {
            return Ok(());
        };
        ensure!(
            state == ShiftState::Running,
            "The night shift goal has ended; start nothing more for it."
        );
        if let Some(why) = self.shift_stop_reason(&run, now_ms())? {
            self.shift_stop(&run, &why)?;
            bail!("The night shift goal stopped. {why}");
        }
        Ok(())
    }

    /// A `done` from the Lead needs a review by the other agent family and
    /// passing checks of the finished checkout.
    fn shift_evidence(
        &self,
        id: &str,
        checkout: Option<&str>,
        review: Option<&str>,
    ) -> Result<String> {
        let book = self.shift_book()?;
        let goal = book
            .goals
            .iter()
            .find(|g| g.id == id && g.state == ShiftState::Running)
            .with_context(|| format!("no running night shift goal {id}"))?;
        let lead = book.run.as_ref().context("no night shift run")?.lead.clone();
        let lead = self.fresh_successor(&lead);
        let started = goal.started_ms.unwrap_or_default();
        let review = review.context("name the reviewer's session with --review")?;
        let sessions = self.summaries(false)?;
        let helpers: Vec<_> = sessions
            .iter()
            .filter(|s| s.helper_of.as_ref() == Some(&lead) && s.created_ms >= started)
            .collect();
        let reviewer = helpers
            .iter()
            .find(|s| s.id.as_str() == review)
            .with_context(|| format!("{review} isn't a reviewer started for this goal"))?;
        let other_family = sessions
            .iter()
            .filter(|s| s.id == lead)
            // What it reviewed was there first.
            .chain(
                helpers
                    .iter()
                    .copied()
                    .filter(|s| s.created_ms < reviewer.created_ms),
            )
            .any(|s| s.agent != reviewer.agent);
        ensure!(other_family, "the review must be by the other agent family");
        // The listed `spoke_ms` falls back to the start; the stored one doesn't.
        let answered = self
            .lock()
            .store
            .session(&reviewer.id)?
            .is_some_and(|r| r.spoke_ms.is_some());
        ensure!(
            answered
                && matches!(
                    reviewer.status,
                    SessionStatus::Waiting | SessionStatus::Done
                ),
            "the review hasn't finished"
        );
        let checkout = checkout.context("run this from the finished checkout")?;
        let root = crate::daemon::checks::repo_root(std::path::Path::new(checkout))
            .context("that folder isn't a git checkout")?;
        let stored = self
            .lock()
            .store
            .latest_checks_of_root(&root)?
            .context("no checks ran there; run `styr checks run`")?;
        let brief = &stored.run.brief;
        ensure!(
            brief.state == ChecksState::Passed && brief.started_ms >= started,
            "the checks haven't passed since this goal started; run `styr checks run`"
        );
        ensure!(
            crate::daemon::checks::checkout_freshness(&root, stored.baseline.as_deref())
                == ChecksFreshness::Matches,
            "the checkout changed after its checks; run `styr checks run` again"
        );
        Ok(format!(
            "Reviewed by {} {review}. Checks passed: {} ({}).",
            reviewer.agent,
            brief.summary,
            root.display()
        ))
    }

    /// Changes need the owner's own terminal: a queued goal is run as the
    /// owner's instruction. Only a report may also come from the Lead.
    pub(super) fn night_shift_request(
        &self,
        request: ShiftRequest,
        peer_pid: Option<u32>,
        launch_id: Option<&str>,
    ) -> Result<ShiftStatus> {
        let owner = self.caller_is_owner(peer_pid);
        // Anyone else must be the Lead the goal was assigned to.
        let session = if owner {
            None
        } else {
            self.local_caller(peer_pid, launch_id)
                .launch()?
                .and_then(|launch| self.session_of_launch(launch))
                .map(|s| s.id)
        };
        let assigned = |id: &str| -> Result<bool> {
            let lead = self.shift_book()?.assigned.get(id).cloned();
            Ok(lead.is_some_and(|lead| Some(self.fresh_successor(&lead)) == session))
        };
        match &request {
            ShiftRequest::List => {}
            ShiftRequest::Done {
                id,
                report,
                checkout,
                review,
            } => {
                let report = if owner {
                    report.clone()
                } else {
                    ensure!(
                        assigned(id)?,
                        "only the Lead given this goal or the owner can report it"
                    );
                    let stopped = self
                        .shift_book()?
                        .goals
                        .iter()
                        .any(|g| g.id == *id && g.state == ShiftState::Stopped);
                    if stopped {
                        report.clone()
                    } else {
                        let proof =
                            self.shift_evidence(id, checkout.as_deref(), review.as_deref())?;
                        // The proof first, so a long report can't cut it off.
                        format!("{proof} {report}")
                    }
                };
                self.shift_finish(id, ShiftState::Done, &report)?;
            }
            ShiftRequest::Failed { id, report } => {
                ensure!(
                    owner || assigned(id)?,
                    "only the Lead given this goal or the owner can report it"
                );
                self.shift_finish(id, ShiftState::Failed, report)?;
            }
            change => {
                ensure!(owner, "Only the owner can do this from their own terminal.");
                self.shift_change(change.clone())?;
            }
        }
        let mut status = self.night_shift_status(now_ms())?;
        if !owner {
            // Goals and reports are the owner's; a Lead sees only its own.
            let mut mine = vec![];
            for goal in status.goals {
                if assigned(&goal.id)? {
                    mine.push(goal);
                }
            }
            ensure!(
                session.is_some() && (!mine.is_empty() || request != ShiftRequest::List),
                "only the owner or the assigned Lead can read the night shift list"
            );
            status.goals = mine;
        }
        Ok(status)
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
            ShiftRequest::Seen => mark_reviewed(&mut self.lock().store, None),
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
