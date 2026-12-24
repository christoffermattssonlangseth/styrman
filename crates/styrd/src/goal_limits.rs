//! Limits on helpers that agents start for a goal: at most `GOAL_ACTIVE_HELPERS`
//! running at once and `GOAL_TOTAL_HELPERS` started in all, without the owner.
//!
//! Admission happens at the launcher's single choke point (`launch_at_with_role`)
//! from a caller origin each entry point states explicitly (`LaunchOrigin`, set
//! with `scoped`). Slots are counted in a goal-scoped ledger kept in the store
//! (keyed by the goal's current lead, merged across fresh successors), not in the
//! crew graph, so deleting history or re-parenting a session cannot change it.

use super::{Daemon, now_ms};
use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::HashSet;
use std::sync::{Arc, Mutex};
use styr_core::SessionStatus;
use styr_core::ids::SessionId;

/// Helpers a goal may have running at once (the Lead does not count).
pub(crate) const GOAL_ACTIVE_HELPERS: usize = 2;
/// Sessions a goal may start through agents without the owner.
pub(crate) const GOAL_TOTAL_HELPERS: usize = 8;
/// An idle (or just reserved) helper counts as running this long after its last update.
const IDLE_ACTIVE_MS: i64 = 10 * 60 * 1000;
/// A working or approval-blocked helper counts as running while updated this recently.
const BUSY_ACTIVE_MS: i64 = 60 * 60 * 1000;
const LEDGER_PREFIX: &str = "goal_launches.";

/// Who caused a launch, stated by the entry point that verified it.
#[derive(Clone, Debug, Default)]
pub(crate) enum LaunchOrigin {
    /// The owner (phone, own terminal) or an unattributed start: never limited.
    #[default]
    Owner,
    /// A new helper an agent session started under `parent`: takes a slot.
    Agent { parent: SessionId },
    /// A fresh/handoff/ladder-retry replacement of `old`: takes over its slot and
    /// never consumes a new one.
    Replaces { old: SessionId },
}

thread_local! {
    static ORIGIN: RefCell<LaunchOrigin> = const { RefCell::new(LaunchOrigin::Owner) };
}

/// Run a synchronous launch with its caller origin visible to the launcher.
pub(crate) fn scoped<T>(origin: LaunchOrigin, f: impl FnOnce() -> T) -> T {
    struct Restore(LaunchOrigin);
    impl Drop for Restore {
        fn drop(&mut self) {
            ORIGIN.with(|o| *o.borrow_mut() = std::mem::take(&mut self.0));
        }
    }
    let _restore = Restore(ORIGIN.with(|o| o.replace(origin)));
    f()
}

pub(crate) fn current_origin() -> LaunchOrigin {
    ORIGIN.with(|o| o.borrow().clone())
}

#[derive(Default)]
pub(super) struct Gate {
    admit: Mutex<()>,
    notifying: Mutex<HashSet<String>>,
    /// Pushes attempted (tests observe this; no device may be paired).
    #[cfg(test)]
    pub(super) attempts: std::sync::atomic::AtomicUsize,
}

#[derive(Clone, Default, Serialize, Deserialize)]
pub(super) struct Slot {
    id: String,
    /// None while the start is in flight.
    session: Option<String>,
    at_ms: i64,
}

#[derive(Default, Serialize, Deserialize)]
struct Ledger {
    #[serde(default)]
    slots: Vec<Slot>,
    /// The owner was told this goal hit the total cap (and a push really went out).
    #[serde(default)]
    notified: bool,
}

/// A reserved or transferred slot. Dropping it without `commit` gives the slot back.
pub(crate) struct SlotGuard {
    daemon: Arc<Daemon>,
    slot: Option<String>,
    replaces: Option<SessionId>,
    done: bool,
}

impl SlotGuard {
    pub(crate) fn commit(mut self, session: &SessionId) {
        self.done = true;
        let d = self.daemon.clone();
        let _gate = d.goal_gate.admit.lock().unwrap_or_else(|p| p.into_inner());
        let result = d.edit_ledgers(|ledger| {
            let mut changed = false;
            for slot in &mut ledger.slots {
                let hit = match (&self.slot, &self.replaces) {
                    (Some(id), _) => &slot.id == id,
                    (None, Some(old)) => slot.session.as_deref() == Some(old.as_str()),
                    _ => false,
                };
                if hit {
                    slot.session = Some(session.to_string());
                    slot.at_ms = now_ms();
                    changed = true;
                }
            }
            changed
        });
        if let Err(error) = result {
            tracing::warn!(%error, %session, "could not record the goal launch");
        }
    }
}

impl Drop for SlotGuard {
    fn drop(&mut self) {
        let Some(id) = self.slot.take().filter(|_| !self.done) else {
            return;
        };
        let d = self.daemon.clone();
        let _gate = d.goal_gate.admit.lock().unwrap_or_else(|p| p.into_inner());
        let _ = d.edit_ledgers(|ledger| {
            let before = ledger.slots.len();
            ledger.slots.retain(|s| s.id != id);
            ledger.slots.len() != before
        });
    }
}

impl Daemon {
    /// Run `edit` on every goal ledger; write back those it reports changed.
    fn edit_ledgers(&self, mut edit: impl FnMut(&mut Ledger) -> bool) -> Result<()> {
        let rows = self.lock().store.meta_with_prefix(LEDGER_PREFIX)?;
        for (key, value) in rows {
            let Ok(mut ledger) = serde_json::from_str::<Ledger>(&value) else {
                continue;
            };
            if edit(&mut ledger) {
                self.lock()
                    .store
                    .set_meta(&key, &serde_json::to_string(&ledger)?)?;
            }
        }
        Ok(())
    }

    /// The goal's ledger: its current lead's, merged with any kept under earlier
    /// leads (fresh moves the goal), which are folded into the current key.
    fn goal_ledger(&self, lead: &SessionId) -> Result<(SessionId, Ledger)> {
        let g = self.lock();
        let current = g.store.current_goal_lead(lead)?;
        let mut merged = Ledger::default();
        let mut keys = g.store.goal_prior_leads(&current)?;
        keys.push(current.clone());
        for id in keys {
            let Some(value) = g.store.meta(&format!("{LEDGER_PREFIX}{id}"))? else {
                continue;
            };
            let part: Ledger = serde_json::from_str(&value).unwrap_or_default();
            merged.slots.extend(part.slots);
            merged.notified |= part.notified;
        }
        Ok((current, merged))
    }

    fn save_goal_ledger(&self, current: &SessionId, ledger: &Ledger) -> Result<()> {
        let mut g = self.lock();
        for id in g.store.goal_prior_leads(current)? {
            g.store.delete_meta(&format!("{LEDGER_PREFIX}{id}"))?;
        }
        g.store.set_meta(
            &format!("{LEDGER_PREFIX}{current}"),
            &serde_json::to_string(ledger)?,
        )
    }

    pub(super) fn slot_running(&self, slot: &Slot, now: i64) -> bool {
        let Some(session) = &slot.session else {
            return now - slot.at_ms <= IDLE_ACTIVE_MS;
        };
        let Ok(Some(s)) = self.summary(&SessionId::from(session.as_str())) else {
            return false;
        };
        match s.status {
            SessionStatus::Working | SessionStatus::NeedsApproval => {
                now - s.updated_ms <= BUSY_ACTIVE_MS
            }
            SessionStatus::Waiting => now - s.updated_ms <= IDLE_ACTIVE_MS,
            SessionStatus::Error | SessionStatus::Done => false,
        }
    }

    /// Admit a launch. `reserve` false only checks (an early, friendly error);
    /// true also takes the slot, atomically per goal, returning a guard that
    /// frees it unless committed. Owner launches always pass.
    pub(crate) fn admit_goal_launch(
        self: &Arc<Self>,
        origin: &LaunchOrigin,
        reserve: bool,
    ) -> Result<Option<SlotGuard>> {
        match origin {
            LaunchOrigin::Owner => Ok(None),
            LaunchOrigin::Replaces { old } => {
                if !reserve {
                    return Ok(None);
                }
                // The replacement inherits the old session's slot, if it had one.
                Ok(Some(SlotGuard {
                    daemon: self.clone(),
                    slot: None,
                    replaces: Some(old.clone()),
                    done: false,
                }))
            }
            LaunchOrigin::Agent { parent } => {
                let Some(lead) = self.goal_lead_for(parent)? else {
                    return Ok(None);
                };
                self.night_shift_admit(&lead)?;
                let _gate = self
                    .goal_gate
                    .admit
                    .lock()
                    .unwrap_or_else(|p| p.into_inner());
                let (current, mut ledger) = self.goal_ledger(&lead)?;
                let now = now_ms();
                if ledger.slots.len() >= GOAL_TOTAL_HELPERS {
                    self.notify_goal_limit(&current, ledger.notified);
                    bail!("This goal reached {GOAL_TOTAL_HELPERS} helpers; ask the owner.");
                }
                let running = ledger
                    .slots
                    .iter()
                    .filter(|s| self.slot_running(s, now))
                    .count();
                if running >= GOAL_ACTIVE_HELPERS {
                    bail!(
                        "This goal already has {GOAL_ACTIVE_HELPERS} helpers running. Wait for one to finish, or ask the owner."
                    );
                }
                if !reserve {
                    return Ok(None);
                }
                let id = ulid::Ulid::generate().to_string();
                ledger.slots.push(Slot {
                    id: id.clone(),
                    session: None,
                    at_ms: now,
                });
                self.save_goal_ledger(&current, &ledger)?;
                Ok(Some(SlotGuard {
                    daemon: self.clone(),
                    slot: Some(id),
                    replaces: None,
                    done: false,
                }))
            }
        }
    }

    /// One push per goal. The marker is set only once a push reached a device, so
    /// a goal with no reachable phone is told again on a later refusal.
    fn notify_goal_limit(self: &Arc<Self>, goal: &SessionId, notified: bool) {
        if notified {
            return;
        }
        let key = goal.to_string();
        if !self
            .goal_gate
            .notifying
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(key.clone())
        {
            return;
        }
        #[cfg(test)]
        self.goal_gate
            .attempts
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let note = crate::push::Notification {
            title: "Goal stopped starting helpers".into(),
            body: format!(
                "The goal has started {GOAL_TOTAL_HELPERS} helpers. Further helpers are refused until you step in."
            ),
            session: Some(goal.clone()),
            category: Some("GOAL_LIMIT"),
            collapse_id: Some(format!("goal-limit-{goal}")),
            request: None,
        };
        let daemon = self.clone();
        let goal = goal.clone();
        let finish = move |sent: bool| {
            if sent {
                daemon.mark_goal_notified(&goal);
            }
            daemon
                .goal_gate
                .notifying
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&key);
        };
        match tokio::runtime::Handle::try_current() {
            Ok(runtime) => {
                let daemon = self.clone();
                runtime.spawn(async move {
                    let results = daemon.push_to_devices(&note, true).await;
                    finish(
                        results
                            .iter()
                            .any(|(_, r)| matches!(r, crate::push::SendResult::Sent)),
                    );
                });
            }
            Err(_) => finish(false),
        }
    }

    pub(super) fn mark_goal_notified(&self, goal: &SessionId) {
        let _gate = self
            .goal_gate
            .admit
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let result = self.goal_ledger(goal).and_then(|(current, mut ledger)| {
            ledger.notified = true;
            self.save_goal_ledger(&current, &ledger)
        });
        if let Err(error) = result {
            tracing::warn!(%error, "could not record the goal limit notice");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use std::path::Path;
    use std::sync::atomic::Ordering::SeqCst;
    use styr_core::event::{EventKind, EventSource};
    use styr_core::ids::{AgentKind, NativeSessionRef};
    use styr_core::ipc::SessionUpdate;

    fn open_fake(_: &str, _: &Path, _: &str, _: &str, _: Option<&str>) -> Result<&'static str> {
        Ok("fake terminal")
    }

    fn open_fails(_: &str, _: &Path, _: &str, _: &str, _: Option<&str>) -> Result<&'static str> {
        bail!("no terminal")
    }

    fn daemon() -> Arc<Daemon> {
        Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap()
    }

    fn goal(d: &Arc<Daemon>) -> SessionId {
        let lead = d
            .set_sharing(&NativeSessionRef::new(AgentKind::Claude, "gl-lead"), true)
            .unwrap();
        d.brief_from_start(&lead, "Ship it", std::slice::from_ref(&lead))
            .unwrap();
        lead
    }

    fn launch_as(
        d: &Arc<Daemon>,
        origin: LaunchOrigin,
        open: crate::launcher::TerminalOpener,
    ) -> Result<SessionId> {
        let dir = tempfile::tempdir().unwrap();
        scoped(origin, || {
            d.launch_at_with_role(
                AgentKind::Claude,
                dir.path().to_path_buf(),
                Some("task".into()),
                "cli".into(),
                None,
                None,
                crate::launcher::random_hex(),
                None,
                None,
                None,
                false,
                None,
                None,
                open,
            )
        })
    }

    fn agent(lead: &SessionId) -> LaunchOrigin {
        LaunchOrigin::Agent {
            parent: lead.clone(),
        }
    }

    fn end(d: &Daemon, id: &SessionId) {
        let s = d.summary(id).unwrap().unwrap();
        d.ingest(
            &SessionUpdate::for_native(NativeSessionRef::new(s.agent, s.native_id)),
            EventSource::Hook,
            vec![EventKind::SessionEnded { reason: None }],
        )
        .unwrap();
    }

    fn slots(d: &Arc<Daemon>, lead: &SessionId) -> Vec<Slot> {
        d.goal_ledger(lead).unwrap().1.slots
    }

    #[tokio::test]
    async fn the_launcher_refuses_a_third_agent_launch_until_one_ends() {
        let d = daemon();
        let lead = goal(&d);
        let a = launch_as(&d, agent(&lead), open_fake).unwrap();
        launch_as(&d, agent(&lead), open_fake).unwrap();
        let err = launch_as(&d, agent(&lead), open_fake).unwrap_err();
        assert_eq!(
            format!("{err:#}"),
            "This goal already has 2 helpers running. Wait for one to finish, or ask the owner."
        );
        // The owner is never limited, and the launch ledger is untouched by it.
        launch_as(&d, LaunchOrigin::Owner, open_fake).unwrap();
        assert_eq!(slots(&d, &lead).len(), 2);
        end(&d, &a);
        launch_as(&d, agent(&lead), open_fake).unwrap();
        assert_eq!(slots(&d, &lead).len(), 3);
    }

    #[tokio::test]
    async fn queued_reviewer_and_pack_launches_state_their_origin_not_the_device() {
        use crate::daemon::context_packs::pack_launch;
        let d = daemon();
        let lead = goal(&d);
        for _ in 0..2 {
            launch_as(&d, agent(&lead), open_fake).unwrap();
        }
        let cwd = Path::new(env!("CARGO_MANIFEST_DIR"));
        let mut agent_launch = pack_launch(AgentKind::Claude, cwd, "review");
        agent_launch.parent = Some(lead.clone());
        agent_launch.agent_origin = true;
        // `pack_launch` hardcodes the `cli` device; the explicit origin still limits it.
        let err = d
            .submit_usage_session(agent_launch.clone(), false, false)
            .unwrap_err();
        assert!(format!("{err:#}").contains("2 helpers running"), "{err:#}");
        // An owner start with an agent-looking device string is not inferred to be an agent.
        let mut owner = agent_launch;
        owner.agent_origin = false;
        owner.device = format!("{}{lead}", crate::peers::AGENT_DEVICE_PREFIX)
            .as_str()
            .into();
        owner.cwd = "/nonexistent-goal-limit-test".into();
        let err = d.submit_usage_session(owner, false, false).unwrap_err();
        assert!(!format!("{err:#}").contains("This goal"), "{err:#}");
    }

    #[tokio::test]
    async fn replacements_take_over_the_slot_and_owner_ones_are_exempt() {
        let d = daemon();
        let lead = goal(&d);
        let first = launch_as(&d, agent(&lead), open_fake).unwrap();
        launch_as(&d, agent(&lead), open_fake).unwrap();
        // Fresh / handoff / ladder retry of `first` at the cap: allowed, still two slots.
        let new = launch_as(&d, LaunchOrigin::Replaces { old: first.clone() }, open_fake).unwrap();
        let ledger = slots(&d, &lead);
        assert_eq!(ledger.len(), 2);
        assert!(
            ledger
                .iter()
                .any(|s| s.session.as_deref() == Some(new.as_str()))
        );
        assert!(
            ledger
                .iter()
                .all(|s| s.session.as_deref() != Some(first.as_str()))
        );
        // A replacement of an owner-started session has no slot to take and takes none.
        let owner_session = launch_as(&d, LaunchOrigin::Owner, open_fake).unwrap();
        launch_as(&d, LaunchOrigin::Replaces { old: owner_session }, open_fake).unwrap();
        assert_eq!(slots(&d, &lead).len(), 2);
        // A failed replacement leaves the old slot where it was.
        let _ = launch_as(&d, LaunchOrigin::Replaces { old: new.clone() }, open_fails);
        assert!(
            slots(&d, &lead)
                .iter()
                .any(|s| s.session.as_deref() == Some(new.as_str()))
        );
    }

    #[tokio::test]
    async fn slots_are_reserved_atomically_and_released_on_failure() {
        let d = daemon();
        let lead = goal(&d);
        // Two starts in flight hold the slots before either session exists.
        let a = d.admit_goal_launch(&agent(&lead), true).unwrap().unwrap();
        let _b = d.admit_goal_launch(&agent(&lead), true).unwrap().unwrap();
        assert!(d.admit_goal_launch(&agent(&lead), true).is_err());
        drop(a);
        let c = d.admit_goal_launch(&agent(&lead), true).unwrap().unwrap();
        drop(c);
        // A launch that fails gives its slot back and does not count as started.
        assert!(launch_as(&d, agent(&lead), open_fails).is_err());
        assert_eq!(slots(&d, &lead).len(), 1);
        launch_as(&d, agent(&lead), open_fake).unwrap();
        assert_eq!(slots(&d, &lead).len(), 2);
    }

    #[tokio::test]
    async fn the_ledger_survives_forget_and_fresh_and_ignores_borrowed_sessions() {
        let d = daemon();
        let lead = goal(&d);
        let mut made = vec![];
        for _ in 0..8 {
            let id = launch_as(&d, agent(&lead), open_fake).unwrap();
            end(&d, &id);
            made.push(id);
        }
        let full = |d: &Arc<Daemon>, from: &SessionId| {
            format!(
                "{:#}",
                d.admit_goal_launch(&agent(from), true).err().unwrap()
            )
        };
        assert_eq!(
            full(&d, &lead),
            "This goal reached 8 helpers; ask the owner."
        );
        for id in &made {
            d.forget_session(id).unwrap();
        }
        assert_eq!(
            full(&d, &lead),
            "This goal reached 8 helpers; ask the owner."
        );
        let fresh = d
            .set_sharing(&NativeSessionRef::new(AgentKind::Claude, "gl-fresh"), true)
            .unwrap();
        d.move_fresh_crew(&lead, &fresh, AgentKind::Claude, None)
            .unwrap();
        assert_eq!(
            full(&d, &fresh),
            "This goal reached 8 helpers; ask the owner."
        );
        assert_eq!(slots(&d, &fresh).len(), 8);

        // An owner-started session that later answers a peer prompt is a crew
        // member but never took a slot.
        let d2 = daemon();
        let lead2 = goal(&d2);
        let borrowed = launch_as(&d2, LaunchOrigin::Owner, open_fake).unwrap();
        d2.remember_helper(&lead2, AgentKind::Claude, &borrowed);
        let held = d2.admit_goal_launch(&agent(&lead2), true).unwrap().unwrap();
        assert_eq!(slots(&d2, &lead2).len(), 1);
        drop(held);
    }

    #[tokio::test]
    async fn stale_busy_helpers_stop_counting_after_an_hour() {
        let d = daemon();
        let lead = goal(&d);
        let id = launch_as(&d, agent(&lead), open_fake).unwrap();
        let s = d.summary(&id).unwrap().unwrap();
        d.ingest(
            &SessionUpdate::for_native(NativeSessionRef::new(s.agent, s.native_id)),
            EventSource::Hook,
            vec![EventKind::TurnStarted { turn: None }],
        )
        .unwrap();
        let slot = slots(&d, &lead).pop().unwrap();
        let now = now_ms();
        assert!(d.slot_running(&slot, now));
        assert!(d.slot_running(&slot, now + 59 * 60 * 1000));
        assert!(!d.slot_running(&slot, now + 61 * 60 * 1000));
        // An in-flight start that never finished also times out.
        let pending = Slot {
            id: "x".into(),
            session: None,
            at_ms: now,
        };
        assert!(d.slot_running(&pending, now));
        assert!(!d.slot_running(&pending, now + 11 * 60 * 1000));
    }

    #[tokio::test]
    async fn the_total_notice_is_marked_only_after_a_push_and_survives_fresh() {
        let d = daemon();
        let lead = goal(&d);
        for _ in 0..8 {
            let id = launch_as(&d, agent(&lead), open_fake).unwrap();
            end(&d, &id);
        }
        // No phone is paired, so nothing was delivered: not marked, tried again.
        assert!(d.admit_goal_launch(&agent(&lead), true).is_err());
        tokio::task::yield_now().await;
        assert!(!d.goal_ledger(&lead).unwrap().1.notified);
        assert!(d.admit_goal_launch(&agent(&lead), true).is_err());
        tokio::task::yield_now().await;
        assert_eq!(d.goal_gate.attempts.load(SeqCst), 2);
        // Once a push went out, later refusals stay quiet, also after a fresh Lead.
        d.mark_goal_notified(&lead);
        let fresh = d
            .set_sharing(&NativeSessionRef::new(AgentKind::Claude, "gl-fresh2"), true)
            .unwrap();
        d.move_fresh_crew(&lead, &fresh, AgentKind::Claude, None)
            .unwrap();
        assert!(d.admit_goal_launch(&agent(&fresh), true).is_err());
        assert!(d.admit_goal_launch(&agent(&lead), true).is_err());
        assert_eq!(d.goal_gate.attempts.load(SeqCst), 2);
        assert!(d.goal_ledger(&fresh).unwrap().1.notified);
    }

    #[tokio::test]
    async fn launches_outside_a_goal_are_unlimited() {
        let d = daemon();
        let plain = d
            .set_sharing(&NativeSessionRef::new(AgentKind::Claude, "plain"), true)
            .unwrap();
        for _ in 0..10 {
            launch_as(&d, agent(&plain), open_fake).unwrap();
        }
    }
}
