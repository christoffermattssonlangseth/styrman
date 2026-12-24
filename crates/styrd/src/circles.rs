//! Helpers going in circles: the ladder's stuck checks, applied to every helper.
//!
//! Reuses `ladder::problem` ("same error 3 times", "no progress for N minutes")
//! and adds "spent $X with no file changed". A hit never interrupts a turn or
//! discards work: the helper is marked paused once its turn is over (nothing
//! else is sent to it except by its Lead or the owner), its Lead is told what
//! was seen, and the owner is only pushed when there is no Lead or the Lead's
//! one retry did not help.
use super::{Daemon, ladder};
use crate::peers;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::sync::Arc;
use std::time::Duration;
use styr_core::SessionStatus;
use styr_core::event::{
    Event, EventKind, EventSource, Level, ToolKind, ToolStatus, now_ms,
};
use styr_core::ids::{DeviceId, NativeSessionRef, SessionId};
use styr_core::ipc::{SessionRole, SessionUpdate};

/// Dollars a helper may spend, since it started or was last resumed, without
/// editing a file. Fixed in code, not a setting.
pub(crate) const SPEND_NO_EDIT_USD: f64 = 3.0;
const TICK: Duration = Duration::from_secs(30);
const STATE_PREFIX: &str = "circles.";
/// Marks helpers started read-only (research, review): they change no files.
const READ_ONLY_PREFIX: &str = "circles_ro.";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Paused {
    reason: String,
    at_ms: i64,
    /// The helper's Lead when it stopped (None: the owner is told directly).
    lead: Option<SessionId>,
    /// The owner still has to be pushed (done by the periodic task).
    owner_due: bool,
    #[serde(default)]
    owner_tries: u32,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct State {
    /// Start of the window the checks look at; moves on when the helper is resumed.
    since_ms: i64,
    /// Times the Lead resumed it after a hit.
    retries: u32,
    /// Seen mid-turn; the pause happens when the turn ends.
    pending: Option<String>,
    /// The checkout when the window started: a change means a file changed.
    fingerprint: Option<String>,
    paused: Option<Paused>,
}

/// Pure check over a helper's events. `read_only` helpers are left out of the
/// spending rule, since reading and reviewing rightly change no files.
pub(crate) fn circle_reason(
    events: &[Event],
    since: i64,
    now: i64,
    minutes: u32,
    watching_from: i64,
    spent_usd: Option<f64>,
    read_only: bool,
) -> Option<String> {
    let last_turn = events
        .iter()
        .filter(|e| e.at_ms >= since)
        .filter(|e| matches!(e.kind, EventKind::TurnStarted { .. } | EventKind::UserMessage { .. }))
        .map(|e| e.at_ms)
        .max()
        .unwrap_or(since);
    let running = !events
        .iter()
        .any(|e| e.at_ms >= last_turn && matches!(e.kind, EventKind::TurnEnded { .. }));
    // While a turn runs only that turn can show silence; after it, errors from
    // the whole window count.
    let from = if running { last_turn } else { since };
    let mut found = ladder::problem(events, from, now, minutes, watching_from);
    if found.as_deref().is_some_and(|f| f.starts_with("no progress")) && command_running(events, from) {
        // A long build is silence, not a stall: a running command is progress.
        found = None;
    }
    found.or_else(|| {
        let spent = spent_usd.filter(|s| *s >= SPEND_NO_EDIT_USD)?;
        (!read_only && !edited(events, since)).then(|| format!("spent ${spent:.2} with no file changed"))
    })
}

fn edited(events: &[Event], since: i64) -> bool {
    events.iter().filter(|e| e.at_ms >= since).any(|e| match &e.kind {
        EventKind::ToolCall { tool, status, output, .. } => match output {
            // An empty diff is a no-op edit.
            Some(styr_core::event::ToolOutput::Diff { diff, .. }) => !diff.trim().is_empty(),
            _ => {
                matches!(tool.kind, ToolKind::Edit | ToolKind::Delete | ToolKind::Move)
                    && *status == ToolStatus::Completed
            }
        },
        _ => false,
    })
}

/// True when the latest event of some tool call says it is still running.
fn command_running(events: &[Event], since: i64) -> bool {
    let mut latest = std::collections::HashMap::new();
    for e in events.iter().filter(|e| e.at_ms >= since) {
        if let EventKind::ToolCall { call, status, .. } = &e.kind {
            latest.insert(call.clone(), *status);
        }
    }
    latest.values().any(|s| matches!(s, ToolStatus::Pending | ToolStatus::Running))
}

/// One transition at a time (check, pause, resume, acknowledgement). Never held
/// while sending a prompt, so it cannot invert with the prompt gate.
static TRANSITIONS: std::sync::Mutex<()> = std::sync::Mutex::new(());
/// Events decoded per check (the newest ones of the window).
const TAIL_EVENTS: u64 = 20_000;
/// Failed owner pushes retried this many times.
const OWNER_TRIES: u32 = 10;

/// What the checkout looks like: HEAD, status and the diff's numbers. A change
/// means a file changed, however it was written (also through a shell command).
fn fingerprint(cwd: &std::path::Path) -> Option<String> {
    use crate::changes::git;
    let head = git(cwd, &["rev-parse", "HEAD"]).ok()?;
    let status = git(cwd, &["status", "--porcelain"]).ok()?;
    let diff = git(cwd, &["diff", "HEAD", "--numstat"]).unwrap_or_default();
    Some(format!("{head}\n{status}\n{diff}"))
}

impl Daemon {
    /// A helper started read-only (called where the launcher records its work).
    pub(crate) fn mark_circles_read_only(&self, helper: &SessionId) {
        let _ = self.lock().store.set_meta(&format!("{READ_ONLY_PREFIX}{helper}"), "1");
    }

    fn circles_state(&self, id: &SessionId) -> State {
        self.lock()
            .store
            .meta(&format!("{STATE_PREFIX}{id}"))
            .ok()
            .flatten()
            .and_then(|v| serde_json::from_str(&v).ok())
            .unwrap_or_default()
    }

    fn save_circles_state(&self, id: &SessionId, state: &State) -> Result<()> {
        let key = format!("{STATE_PREFIX}{id}");
        let mut g = self.lock();
        if *state == State::default() {
            g.store.delete_meta(&key)
        } else {
            g.store.set_meta(&key, &serde_json::to_string(state)?)
        }
    }

    /// True while the helper is held: nothing queued may reach it.
    pub(crate) fn circles_paused(&self, id: &SessionId) -> bool {
        self.circles_state(id).paused.is_some()
    }

    /// The helper's turn just ended.
    pub(super) fn circles_turn_ended(&self, id: &SessionId) {
        if let Err(error) = self.circles_check(id, true) {
            tracing::warn!(%error, session = %id, "circles check");
        }
    }

    fn circles_spent(&self, id: &SessionId, since: i64) -> Option<f64> {
        let totals = self.lock().store.token_totals(id, since).ok()?;
        super::tokens::breakdown(&self.token_prices(), totals).0.and_then(|u| u.estimated_usd)
    }

    fn circles_check(&self, id: &SessionId, turn_ended: bool) -> Result<()> {
        let Some(s) = self.summary(id)?.filter(|s| s.shared) else {
            return Ok(());
        };
        let helper = s.helper_of.is_some() || s.worker;
        if !helper
            || s.role == Some(SessionRole::Lead)
            || matches!(s.status, SessionStatus::Done | SessionStatus::NeedsApproval)
            // A ladder runs its own check and retry.
            || self.ladder_history(id).is_some()
        {
            return Ok(());
        }
        let first = self.circles_state(id);
        if first.paused.is_some() {
            return Ok(());
        }
        // Slow reads (events, git) happen before the transition lock.
        let events = {
            let g = self.lock();
            let from = g.store.window_start_seq(id, first.since_ms, TAIL_EVENTS)?;
            g.store.events_since(id, from, TAIL_EVENTS as u32 + 1_000)?
        };
        let read_only = self.lock().store.meta(&format!("{READ_ONLY_PREFIX}{id}"))?.is_some();
        let now_print = s.cwd.as_deref().and_then(fingerprint);
        let spent = self.circles_spent(id, first.since_ms);
        let now = now_ms();

        let _turn = TRANSITIONS.lock().unwrap_or_else(|p| p.into_inner());
        // The state may have changed while reading: decide on the current one.
        let mut state = self.circles_state(id);
        if state.paused.is_some() {
            return Ok(());
        }
        let changed = matches!((&state.fingerprint, &now_print), (Some(a), Some(b)) if a != b);
        if state.fingerprint.is_none() && now_print.is_some() {
            state.fingerprint = now_print.clone();
            self.save_circles_state(id, &state)?;
        }
        let reason = circle_reason(
            &events,
            state.since_ms,
            now,
            ladder::DEFAULT_STUCK_MINUTES,
            ladder::process_started(),
            spent.filter(|_| !changed),
            read_only,
        )
        .or_else(|| state.pending.clone());
        let Some(reason) = reason else {
            return Ok(());
        };
        if !turn_ended && s.status == SessionStatus::Working {
            // Pause after its turn, never in the middle of it.
            if state.pending.is_none() {
                state.pending = Some(reason);
                self.save_circles_state(id, &state)?;
            }
            return Ok(());
        }
        let lead = s
            .helper_of
            .as_ref()
            .map(|l| self.fresh_successor(l))
            .filter(|l| self.summary(l).ok().flatten().is_some_and(|x| x.shared && x.status != SessionStatus::Done));
        // Saved before anyone is told, so a restart cannot leave a message about
        // a pause that never took effect.
        let tell_lead = lead.clone().filter(|_| state.retries == 0);
        state.pending = None;
        let at_ms = now_ms();
        state.paused = Some(Paused {
            reason: reason.clone(),
            at_ms,
            lead: lead.clone(),
            owner_due: tell_lead.is_none(),
            owner_tries: 0,
        });
        self.save_circles_state(id, &state)?;
        drop(_turn);

        let name = s.name.clone().or_else(|| s.title.clone()).unwrap_or_else(|| id.to_string());
        let mut told_lead = false;
        if let Some(lead) = tell_lead {
            let text = format!(
                "Styrman paused helper {id} ({name}): {reason}. Its work is kept. You may retry once \
                 (send it a clearer instruction with `styr send {id} \"...\"`), reassign the task, or drop it. \
                 The owner is told only if the retry fails."
            );
            told_lead = self.send_prompt(&lead, &text, DeviceId::from("styrman"), None).is_ok();
            if !told_lead {
                // The Lead could not be reached: the owner hears instead.
                let _turn = TRANSITIONS.lock().unwrap_or_else(|p| p.into_inner());
                let mut state = self.circles_state(id);
                if let Some(p) = state.paused.as_mut().filter(|p| p.at_ms == at_ms) {
                    p.owner_due = true;
                    self.save_circles_state(id, &state)?;
                }
            }
        }
        let native = NativeSessionRef::new(s.agent, s.native_id.clone());
        let who = if told_lead { "Its Lead was told" } else { "You were told" };
        let _ = self.ingest(
            &SessionUpdate::for_native(native),
            EventSource::Daemon,
            vec![EventKind::Notice {
                level: Level::Warning,
                text: format!(
                    "Styrman paused this helper: {reason}. Its work is kept. {who}; a message from its Lead or you resumes it."
                ),
            }],
        );
        self.notify_session_changed(id);
        Ok(())
    }

    /// Called before a prompt is delivered. While a helper is paused only its
    /// Lead (once) or the owner may send to it. Returns the state to put back if
    /// delivery then fails, so a refused prompt neither resumes nor uses the retry.
    pub(super) fn circles_prompt(&self, id: &SessionId, device: &DeviceId) -> Result<Option<State>> {
        let _turn = TRANSITIONS.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = self.circles_state(id);
        let Some(paused) = state.paused.clone() else {
            return Ok(None);
        };
        if let Some(sender) = device.as_str().strip_prefix(peers::AGENT_DEVICE_PREFIX) {
            let sender = self.fresh_successor(&SessionId::from(sender));
            if paused.lead.as_ref() != Some(&sender) {
                bail!(
                    "this helper is paused ({}). Only its Lead or the owner can resume it.",
                    paused.reason
                );
            }
            if state.retries >= 1 {
                bail!(
                    "this helper went in circles again after its retry ({}). Only the owner can resume it.",
                    paused.reason
                );
            }
        } else if Self::requires_text_prompt(&self.lock().store, device)? {
            // Team mode: a member who is not the owner cannot resume it.
            bail!("this helper is paused ({}). Only its Lead or the owner can resume it.", paused.reason);
        }
        let before = state.clone();
        // A new window so the same history does not trip the checks again.
        state.paused = None;
        state.pending = None;
        state.retries += 1;
        state.since_ms = now_ms();
        state.fingerprint = None;
        self.save_circles_state(id, &state).context("saving the resumed helper")?;
        self.notify_session_changed(id);
        Ok(Some(before))
    }

    /// Delivery was refused after `circles_prompt` resumed the helper: undo it.
    pub(super) fn circles_restore(&self, id: &SessionId, before: State) {
        let _turn = TRANSITIONS.lock().unwrap_or_else(|p| p.into_inner());
        let _ = self.save_circles_state(id, &before);
        self.notify_session_changed(id);
    }

    /// Pauses whose owner still has to be told (and how often it was tried).
    fn circles_owner_due(&self) -> Vec<(SessionId, i64, String)> {
        let rows = self.lock().store.meta_with_prefix(STATE_PREFIX).unwrap_or_default();
        let mut due = vec![];
        for (key, value) in rows {
            let Some(id) = key.strip_prefix(STATE_PREFIX).map(SessionId::from) else {
                continue;
            };
            if !self.lock().store.session(&id).ok().flatten().is_some() {
                // The helper was deleted: its pause goes with it.
                let mut g = self.lock();
                let _ = g.store.delete_meta(&key);
                let _ = g.store.delete_meta(&format!("{READ_ONLY_PREFIX}{id}"));
                continue;
            }
            let Ok(state) = serde_json::from_str::<State>(&value) else {
                continue;
            };
            if let Some(p) = state.paused.filter(|p| p.owner_due) {
                due.push((id, p.at_ms, p.reason));
            }
        }
        due
    }

    /// The push for the pause made at `at_ms` went out (or has no one to reach,
    /// or ran out of tries). A newer pause is left alone.
    fn circles_owner_done(&self, id: &SessionId, at_ms: i64, delivered: bool) {
        let _turn = TRANSITIONS.lock().unwrap_or_else(|p| p.into_inner());
        let mut state = self.circles_state(id);
        if let Some(p) = state.paused.as_mut().filter(|p| p.at_ms == at_ms) {
            p.owner_tries += 1;
            if delivered || p.owner_tries >= OWNER_TRIES {
                p.owner_due = false;
            }
            let _ = self.save_circles_state(id, &state);
        }
    }
}

/// Watches working helpers for silence and pushes the owner when due.
pub(crate) async fn run(d: Arc<Daemon>, mut stop: tokio::sync::watch::Receiver<bool>) {
    loop {
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return,
            _ = tokio::time::sleep(TICK) => {}
        }
        let work = d.clone();
        let due = tokio::task::spawn_blocking(move || {
            let working = work
                .summaries(false)
                .unwrap_or_default()
                .into_iter()
                .filter(|s| s.shared && s.status == SessionStatus::Working)
                .map(|s| s.id)
                .collect::<Vec<_>>();
            for id in working {
                if let Err(error) = work.circles_check(&id, false) {
                    tracing::warn!(%error, session = %id, "circles check");
                }
            }
            work.circles_owner_due()
        })
        .await
        .unwrap_or_default();
        for (id, at_ms, reason) in due {
            let note = crate::push::Notification {
                title: "A helper is going in circles".into(),
                body: format!("{reason}. It is paused and its work is kept."),
                session: Some(id.clone()),
                category: Some(if d.mode() == crate::policy::Mode::Personal {
                    "TURN_FAILED"
                } else {
                    "AGENT_UPDATE"
                }),
                collapse_id: Some(format!("circles-{id}")),
                request: None,
            };
            let results = d.push_to_devices(&note, true).await;
            // No paired phone: nobody to reach. Otherwise one success is enough.
            let delivered = results.is_empty()
                || results.iter().any(|(_, r)| matches!(r, crate::push::SendResult::Sent));
            d.circles_owner_done(&id, at_ms, delivered);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::event::{TurnEndReason, ToolInfo};

    fn ev(at_ms: i64, kind: EventKind) -> Event {
        Event {
            session: "h".into(),
            seq: at_ms as u64,
            at_ms,
            source: EventSource::Hook,
            app_prompt_read: false,
            kind,
        }
    }
    fn tool(call: &str, kind: ToolKind, status: ToolStatus, output: Option<styr_core::event::ToolOutput>) -> EventKind {
        EventKind::ToolCall {
            call: call.into(),
            tool: ToolInfo {
                name: "t".into(),
                kind,
                title: "t".into(),
                input: serde_json::Value::Null,
                locations: vec![],
            },
            status,
            output,
        }
    }
    fn failed(call: &str) -> EventKind {
        tool(
            call,
            ToolKind::Execute,
            ToolStatus::Failed,
            Some(styr_core::event::ToolOutput::Text { text: "boom".into(), truncated: false }),
        )
    }
    const MIN: i64 = 60_000;

    #[test]
    fn same_error_three_times_is_a_circle() {
        let mut events = vec![ev(1000, EventKind::TurnStarted { turn: None })];
        for (i, c) in ["a", "b", "c"].iter().enumerate() {
            events.push(ev(2000 + i as i64, failed(c)));
        }
        events.push(ev(3000, EventKind::TurnEnded { turn: None, reason: TurnEndReason::EndTurn, last_message: None }));
        let r = circle_reason(&events, 0, 4000, 15, 0, None, false);
        assert_eq!(r.as_deref(), Some("same error 3 times"));
        // Two are fine.
        assert!(circle_reason(&events[..3], 0, 4000, 15, 0, None, false).is_none());
    }

    #[test]
    fn silence_in_a_running_turn_counts_but_a_running_command_does_not() {
        let started = ev(1000, EventKind::TurnStarted { turn: None });
        assert_eq!(
            circle_reason(&[started.clone()], 0, 1000 + 16 * MIN, 15, 0, None, false).as_deref(),
            Some("no progress for 15 minutes")
        );
        let build = ev(1500, tool("b", ToolKind::Execute, ToolStatus::Running, None));
        assert!(circle_reason(&[started.clone(), build], 0, 1000 + 16 * MIN, 15, 0, None, false).is_none());
        // An earlier finished turn does not hide silence in the next one.
        let old = [
            ev(10, EventKind::TurnStarted { turn: None }),
            ev(20, EventKind::TurnEnded { turn: None, reason: TurnEndReason::EndTurn, last_message: None }),
            ev(1000, EventKind::TurnStarted { turn: None }),
        ];
        assert!(circle_reason(&old, 0, 1000 + 16 * MIN, 15, 0, None, false).is_some());
    }

    #[test]
    fn spending_without_a_file_change_is_a_circle_unless_read_only_or_edited() {
        let turn = ev(1000, EventKind::TurnStarted { turn: None });
        let end = ev(2000, EventKind::TurnEnded { turn: None, reason: TurnEndReason::EndTurn, last_message: None });
        let events = vec![turn.clone(), end.clone()];
        let r = circle_reason(&events, 0, 3000, 15, 0, Some(3.5), false);
        assert_eq!(r.as_deref(), Some("spent $3.50 with no file changed"));
        assert!(circle_reason(&events, 0, 3000, 15, 0, Some(2.9), false).is_none());
        assert!(circle_reason(&events, 0, 3000, 15, 0, Some(9.0), true).is_none());
        // A no-op edit (empty diff) is not a file change.
        let noop = tool("n", ToolKind::Edit, ToolStatus::Completed, Some(styr_core::event::ToolOutput::Diff { path: "a".into(), diff: " ".into() }));
        let nothing = vec![turn.clone(), ev(1500, noop), end.clone()];
        assert!(circle_reason(&nothing, 0, 3000, 15, 0, Some(9.0), false).is_some());
        let edited = vec![turn, ev(1500, tool("e", ToolKind::Edit, ToolStatus::Completed, None)), end];
        assert!(circle_reason(&edited, 0, 3000, 15, 0, Some(9.0), false).is_none());
    }

    #[test]
    fn a_new_window_ignores_old_events() {
        let mut events = vec![ev(1000, EventKind::TurnStarted { turn: None })];
        for (i, c) in ["a", "b", "c"].iter().enumerate() {
            events.push(ev(2000 + i as i64, failed(c)));
        }
        events.push(ev(3000, EventKind::TurnEnded { turn: None, reason: TurnEndReason::EndTurn, last_message: None }));
        assert!(circle_reason(&events, 3500, 4000, 15, 0, Some(50.0), true).is_none());
    }

    fn session(d: &Daemon, name: &str) -> SessionId {
        let native = NativeSessionRef::new(styr_core::ids::AgentKind::Claude, name);
        let (id, _) = d
            .ingest(
                &SessionUpdate::for_native(native.clone()),
                EventSource::Hook,
                vec![EventKind::SessionStarted {
                    agent: styr_core::ids::AgentKind::Claude,
                    native: native.clone(),
                    cwd: None,
                    model: None,
                    workspace_roots: vec![],
                    title: None,
                    start: styr_core::event::StartKind::New,
                }],
            )
            .unwrap();
        d.set_sharing(&native, true).unwrap();
        id
    }

    fn put(d: &Daemon, id: &SessionId, kinds: Vec<EventKind>) {
        let s = d.summary(id).unwrap().unwrap();
        let update = SessionUpdate::for_native(NativeSessionRef::new(s.agent, s.native_id));
        d.ingest(&update, EventSource::Hook, kinds).unwrap();
    }

    #[test]
    fn window_start_reads_only_the_newest_events() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let id = session(&d, "w");
        put(&d, &id, (0..50).map(|_| EventKind::TurnStarted { turn: None }).collect());
        let g = d.lock();
        let last = g.store.events_since(&id, 0, 1000).unwrap().last().unwrap().seq;
        assert_eq!(g.store.window_start_seq(&id, 0, 10).unwrap(), last - 10);
        assert!(g.store.window_start_seq(&id, 0, 10_000).unwrap() < 5);
        assert_eq!(g.store.window_start_seq(&id, i64::MAX, 10_000).unwrap(), last);
    }

    #[test]
    fn a_deleted_helpers_pause_is_dropped() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let gone = SessionId::from("never-existed");
        let mut state = State::default();
        state.paused = Some(Paused { reason: "x".into(), at_ms: 1, lead: None, owner_due: true, owner_tries: 0 });
        d.save_circles_state(&gone, &state).unwrap();
        assert!(d.circles_owner_due().is_empty());
        assert_eq!(d.circles_state(&gone), State::default());
    }

    #[tokio::test]
    async fn a_looping_helper_is_paused_after_its_turn_and_only_its_lead_resumes_it() {
        let d = Daemon::open(crate::store::Store::open_in_memory().unwrap(), vec![]).unwrap();
        let lead = session(&d, "lead");
        let helper = session(&d, "helper");
        let other = session(&d, "other");
        d.remember_helper(&lead, styr_core::ids::AgentKind::Claude, &helper);
        let mut kinds = vec![EventKind::TurnStarted { turn: None }];
        kinds.extend(["a", "b", "c"].map(failed));
        kinds.push(EventKind::TurnEnded { turn: None, reason: TurnEndReason::EndTurn, last_message: None });
        put(&d, &helper, kinds);
        d.circles_turn_ended(&helper);

        let state = d.circles_state(&helper);
        let paused = state.paused.expect("paused");
        assert_eq!(paused.reason, "same error 3 times");
        assert_eq!(paused.lead.as_ref(), Some(&lead));
        let notices = d.events(&helper, 0, 500).unwrap();
        assert!(notices.iter().any(|e| matches!(&e.kind, EventKind::Notice { text, .. } if text.starts_with("Styrman paused this helper"))));

        // A stranger agent cannot wake it; its Lead and the owner can.
        let stranger = DeviceId::from(format!("agent:{other}").as_str());
        assert!(d.circles_prompt(&helper, &stranger).is_err());
        assert!(d.circles_state(&helper).paused.is_some());
        // Queued prompts are held while paused.
        assert!(d.circles_paused(&helper));
        assert!(!d.pump_terminal(&helper));
        let lead_device = DeviceId::from(format!("agent:{lead}").as_str());
        // A refused delivery neither resumes nor spends the retry.
        // A hook waiting for a prompt does not receive a queued one while paused.
        d.prompts.submit(&helper, crate::prompts::QueuedPrompt::new("queued", stranger.clone(), None));
        let wait = Duration::from_millis(50);
        assert!(d.wait_for_prompt(&helper, wait).await.is_none());
        let undo = d.circles_prompt(&helper, &lead_device).unwrap().unwrap();
        assert!(d.circles_state(&helper).paused.is_none());
        d.circles_restore(&helper, undo);
        let state = d.circles_state(&helper);
        assert!(state.paused.is_some());
        assert_eq!(state.retries, 0);
        let before = d.circles_prompt(&helper, &lead_device).unwrap();
        assert!(before.is_some());
        // Resumed: the held prompt is delivered, intact.
        assert_eq!(d.wait_for_prompt(&helper, wait).await.unwrap().text, "queued");
        let state = d.circles_state(&helper);
        assert!(state.paused.is_none());
        assert_eq!(state.retries, 1);
        // The old errors no longer count in the new window.
        d.circles_turn_ended(&helper);
        assert!(d.circles_state(&helper).paused.is_none());
        // After the one retry went wrong again, the Lead may not resume it a second time.
        let mut again = d.circles_state(&helper);
        again.paused = Some(Paused { reason: "x".into(), at_ms: 5, lead: Some(lead.clone()), owner_due: true, owner_tries: 0 });
        d.save_circles_state(&helper, &again).unwrap();
        assert!(d.circles_prompt(&helper, &lead_device).is_err());
        assert!(d.circles_prompt(&helper, &DeviceId::from("phone")).unwrap().is_some());
        // An acknowledgement for an older pause does not clear a newer one.
        d.save_circles_state(&helper, &again).unwrap();
        d.circles_owner_done(&helper, 4, true);
        assert!(d.circles_state(&helper).paused.unwrap().owner_due);
        // A failed push is retried, a delivered one is cleared.
        d.circles_owner_done(&helper, 5, false);
        assert!(d.circles_state(&helper).paused.unwrap().owner_due);
        d.circles_owner_done(&helper, 5, true);
        assert!(!d.circles_state(&helper).paused.unwrap().owner_due);
        // An ordinary session (no Lead) is never touched.
        put(&d, &other, vec![failed("x"), failed("y"), failed("z")]);
        d.circles_turn_ended(&other);
        assert_eq!(d.circles_state(&other), State::default());
    }
}
