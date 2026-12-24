//! Push levels: each phone may let a kind of alert come now, wait for a round-up at the
//! times it chose, or never come. And bundling: ordinary finished turns held for a while
//! (a walk), then counted in one push.
//!
//! Levels only narrow what the phone's notification switches let through (`push::wants`);
//! a phone that never set any gets every alert as before. What's held is stored without
//! its text, and looked up again when the round-up goes out, so it counts only what still
//! needs the person then; when nothing does, nothing is sent. The Mac keeps the clock: a
//! bundle ends here also if the phone is gone.

use super::Daemon;
use super::night::plan::{clock, next_local};
use crate::push::{Notification, SendResult, wants};
use crate::store::DeviceRecord;
use crate::store::roundup_store::HeldPush;
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;
use styr_core::SessionStatus;
use styr_core::event::{EventKind, now_ms};
use styr_core::ids::{RequestId, SessionId};
use styr_core::jobs::JobOutcome;
use styr_core::night::NightState;
use styr_core::phone::{AlertKind, PushLevel, ServerMsg};

/// The round-up's own push category: a tap opens the Inbox.
pub(crate) const CATEGORY: &str = "ROUNDUP";
const TICK: Duration = Duration::from_secs(20);
const DAY_MS: i64 = 24 * 3600 * 1000;
/// A request must stay open this long past its round-up: for the tick and the sending, and
/// for the person to answer.
const ANSWER_MS: i64 = 2 * 60_000;
/// Held longer than this (a phone without a push token), it's no longer news.
const KEEP_MS: i64 = 3 * DAY_MS;
const MAX_TRIES: u32 = 5;
const MAX_TIMES: usize = 8;
const MAX_BUNDLE_MINUTES: u32 = 240;

/// Every push category a level applies to, and the kind it belongs to.
const CATEGORIES: [(&str, AlertKind); 19] = [
    ("PERMISSION", AlertKind::Approvals),
    ("PERMISSION_REMINDER", AlertKind::Approvals),
    ("QUESTION", AlertKind::Approvals),
    ("ADMIN", AlertKind::Approvals),
    ("TURN_FAILED", AlertKind::Failures),
    ("BUDGET", AlertKind::Failures),
    ("GOAL_LIMIT", AlertKind::Failures),
    ("USAGE_DECISION", AlertKind::Failures),
    ("TURN", AlertKind::Finished),
    ("SHARED", AlertKind::Shared),
    ("JOB", AlertKind::Jobs),
    ("NIGHT", AlertKind::Nights),
    ("TASK", AlertKind::Tasks),
    ("TASK_DUE", AlertKind::Tasks),
    ("DECK", AlertKind::Tasks),
    ("HANDOFF", AlertKind::Tasks),
    ("USAGE_RESULT", AlertKind::Usage),
    ("AGENT_UPDATE", AlertKind::Updates),
    ("BRIEF", AlertKind::Brief),
];

fn lookup(category: &str) -> Option<(&'static str, AlertKind)> {
    CATEGORIES.into_iter().find(|(name, _)| *name == category)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Delivery {
    Now,
    /// Kept for the round-up.
    Hold,
    Drop,
}

/// What one phone chose.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub(crate) struct Plan {
    levels: BTreeMap<String, PushLevel>,
    /// "HH:MM", sorted.
    times: Vec<String>,
    /// When `times` last changed: a time added now that already passed today waits for
    /// tomorrow.
    times_set_ms: i64,
    /// The last bundle's end, also after it's over (what was held before it is due).
    bundle_until_ms: i64,
}

impl Plan {
    fn level(&self, kind: AlertKind) -> PushLevel {
        let level = self.levels.get(kind.as_str()).copied().unwrap_or_default();
        // Without a time a round-up would never come: don't hold for it.
        if level == PushLevel::RoundUp && self.times.is_empty() {
            PushLevel::Now
        } else {
            level
        }
    }

    fn clocks(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.times.iter().filter_map(|t| clock(t).ok())
    }

    /// The latest round-up time that has passed, within a day.
    fn last_time(&self, now: i64) -> Option<i64> {
        self.clocks()
            .map(|(h, m)| next_local(h, m, now - DAY_MS))
            .filter(|t| *t <= now)
            .max()
    }

    fn next_time(&self, now: i64) -> Option<i64> {
        self.clocks().map(|(h, m)| next_local(h, m, now)).min()
    }

    fn bundling(&self, now: i64) -> bool {
        now < self.bundle_until_ms
    }

    /// Whether an alert held at `at` should go out by now.
    fn due(&self, kind: AlertKind, at: i64, now: i64) -> bool {
        if kind == AlertKind::Finished {
            if self.bundling(now) {
                return false;
            }
            if at < self.bundle_until_ms {
                return true;
            }
        }
        match self.level(kind) {
            PushLevel::RoundUp => {
                now - at >= DAY_MS
                    || self
                        .last_time(now)
                        .is_some_and(|t| at.max(self.times_set_ms) < t)
            }
            // It no longer waits for a time: send what was held.
            PushLevel::Now | PushLevel::Never => true,
        }
    }
}

/// "2 answers waiting · 1 job"; `None` when there's nothing to say.
fn headline(counts: &BTreeMap<AlertKind, usize>) -> Option<String> {
    let parts: Vec<String> = counts
        .iter()
        .filter(|(_, n)| **n > 0)
        .map(|(kind, n)| {
            let (one, many) = match kind {
                AlertKind::Approvals => ("request to review", "requests to review"),
                AlertKind::Failures => ("failure", "failures"),
                AlertKind::Finished => ("answer waiting", "answers waiting"),
                AlertKind::Shared => ("new session", "new sessions"),
                AlertKind::Jobs => ("job", "jobs"),
                AlertKind::Nights => ("night run", "night runs"),
                AlertKind::Tasks => ("task", "tasks"),
                AlertKind::Usage => ("usage update", "usage updates"),
                AlertKind::Updates => ("agent update", "agent updates"),
                AlertKind::Brief => ("morning brief", "morning briefs"),
            };
            format!("{n} {}", if *n == 1 { one } else { many })
        })
        .collect();
    (!parts.is_empty()).then(|| parts.join(" · "))
}

/// What a held alert is about, to look it up again; its text wasn't kept.
fn held_notification(row: &HeldPush, category: &'static str) -> Notification {
    Notification {
        title: String::new(),
        body: String::new(),
        session: row.session.clone(),
        category: Some(category),
        collapse_id: None,
        request: row.request.clone(),
    }
}

/// Hold and send a phone's round-ups when they're due.
pub async fn run(daemon: Arc<Daemon>, mut stop: tokio::sync::watch::Receiver<bool>) {
    loop {
        daemon.send_due_roundups(now_ms()).await;
        tokio::select! {
            _ = stop.wait_for(|v| *v) => return,
            _ = daemon.roundup_wake.notified() => {}
            _ = tokio::time::sleep(TICK) => {}
        }
    }
}

impl Daemon {
    fn push_plan(&self, device: &str) -> Result<Plan> {
        Ok(match self.lock().store.push_plan(device)? {
            Some(json) => serde_json::from_str(&json)?,
            None => Plan::default(),
        })
    }

    fn change_plan(&self, device: &str, change: impl FnOnce(&mut Plan)) -> Result<()> {
        {
            let mut g = self.lock();
            let mut plan: Plan = g
                .store
                .push_plan(device)?
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default();
            change(&mut plan);
            g.store
                .set_push_plan(device, &serde_json::to_string(&plan)?)?;
        }
        self.roundup_wake.notify_one();
        Ok(())
    }

    pub(crate) fn push_plan_msg(&self, device: &str) -> Result<ServerMsg> {
        let plan = self.push_plan(device)?;
        Ok(ServerMsg::PushPlan {
            bundle_until_ms: plan.bundling(now_ms()).then_some(plan.bundle_until_ms),
            levels: plan.levels,
            times: plan.times,
        })
    }

    pub(crate) fn set_push_levels(
        &self,
        device: &str,
        mut levels: BTreeMap<String, PushLevel>,
        times: Vec<String>,
    ) -> Result<()> {
        levels.retain(|kind, level| {
            *level != PushLevel::Now && AlertKind::ALL.iter().any(|k| k.as_str() == kind)
        });
        let mut times = times
            .iter()
            .map(|t| clock(t).map(|(h, m)| format!("{h:02}:{m:02}")))
            .collect::<Result<Vec<_>>>()?;
        times.sort();
        times.dedup();
        anyhow::ensure!(
            times.len() <= MAX_TIMES,
            "at most {MAX_TIMES} round-up times a day"
        );
        self.change_plan(device, |plan| {
            if plan.times != times {
                plan.times_set_ms = now_ms();
            }
            plan.levels = levels;
            plan.times = times;
        })
    }

    /// Hold finished turns for `minutes` from now; 0 ends the bundle and sends it.
    pub(crate) fn bundle_finishes(&self, device: &str, minutes: u32) -> Result<()> {
        let now = now_ms();
        let until = now + i64::from(minutes.min(MAX_BUNDLE_MINUTES)) * 60_000;
        self.change_plan(device, |plan| {
            if minutes > 0 || plan.bundling(now) {
                plan.bundle_until_ms = until;
            }
        })
    }

    /// What this phone's levels say about `n`, once its switches let it through.
    pub(crate) fn push_delivery(&self, device: &str, n: &Notification) -> Delivery {
        let Some((_, kind)) = n.category.and_then(lookup) else {
            return Delivery::Now;
        };
        let plan = match self.push_plan(device) {
            Ok(plan) => plan,
            Err(error) => {
                tracing::warn!(%error, %device, "could not read push levels");
                return Delivery::Now;
            }
        };
        let now = now_ms();
        let level = plan.level(kind);
        let bundled = kind == AlertKind::Finished && plan.bundling(now);
        if level == PushLevel::Now && !bundled {
            return Delivery::Now;
        }
        // Notify on every reply wins for its session.
        if kind == AlertKind::Finished
            && let Some(session) = &n.session
            && self
                .summary(session)
                .ok()
                .flatten()
                .is_some_and(|s| s.notify_replies)
        {
            return Delivery::Now;
        }
        if level == PushLevel::Never {
            Delivery::Drop
        } else if !bundled && self.cannot_wait(n, kind, plan.next_time(now)) {
            Delivery::Now
        } else {
            Delivery::Hold
        }
    }

    /// Failures, anything with a deadline before the next round-up, and approvals other
    /// agents are waiting behind come now also at the round-up level.
    fn cannot_wait(&self, n: &Notification, kind: AlertKind, next: Option<i64>) -> bool {
        let id = |prefix| n.request.as_deref().and_then(|r| r.strip_prefix(prefix));
        match kind {
            AlertKind::Failures => true,
            AlertKind::Tasks => n.category == Some("TASK_DUE"),
            AlertKind::Jobs => id("job-").is_some_and(|id| {
                let run = self.lock().store.job_run(id).ok().flatten();
                run.is_some_and(|r| r.run.outcome == JobOutcome::Failed)
            }),
            AlertKind::Nights => id("night-").is_some_and(|id| {
                let night = self.lock().store.night(id).ok().flatten();
                night.is_some_and(|n| n.state == NightState::Failed)
            }),
            AlertKind::Approvals => {
                let Some(session) = &n.session else {
                    return false;
                };
                let blocks = self
                    .summary(session)
                    .ok()
                    .flatten()
                    .is_none_or(|s| !s.waiting_on.is_empty());
                blocks
                    || n.request.as_deref().is_some_and(|request| {
                        self.request_deadline(session, &request.into())
                            .is_some_and(|deadline| {
                                next.is_none_or(|next| deadline <= next + ANSWER_MS)
                            })
                    })
            }
            _ => false,
        }
    }

    fn request_deadline(&self, session: &SessionId, request: &RequestId) -> Option<i64> {
        let g = self.lock();
        let seq = g.store.permission_seq(session, request).ok().flatten()?;
        let events = g.store.events_since(session, seq - 1, 1).ok()?;
        match events.into_iter().next()?.kind {
            EventKind::PermissionRequested { expires_at_ms, .. } => expires_at_ms,
            _ => None,
        }
    }

    pub(crate) fn holds_finish(&self, device: &str, n: &Notification) -> bool {
        n.category == Some("TURN") && self.push_delivery(device, n) == Delivery::Hold
    }

    /// Whether to send `n` right away; if it waits for a round-up, it's put there.
    pub(crate) fn push_goes_now(&self, device: &str, n: &Notification) -> bool {
        match self.push_delivery(device, n) {
            Delivery::Now => true,
            Delivery::Drop => false,
            Delivery::Hold => match self.hold_push(device, n) {
                Ok(()) => false,
                Err(error) => {
                    tracing::warn!(%error, %device, "could not hold a push for the round-up");
                    true
                }
            },
        }
    }

    /// Keep a finished turn that's too short for a push of its own for the phones that are
    /// bundling: their count is of every answer waiting by then.
    pub(crate) async fn bundle_short_finish(self: &Arc<Self>, n: &Notification) {
        let devices = match self.lock_store_devices() {
            Ok(devices) => devices,
            Err(error) => {
                tracing::warn!(%error, "listing devices for a bundle");
                return;
            }
        };
        for d in devices {
            if d.revoked
                || d.push_token.is_none()
                || !self.push_plan(&d.id).is_ok_and(|p| p.bundling(now_ms()))
                || !wants(&d, n.category)
                || !self.can_receive_push(&d.id, n).await
                || !self.holds_finish(&d.id, n)
            {
                continue;
            }
            if let Err(error) = self.hold_push(&d.id, n) {
                tracing::warn!(%error, device = %d.id, "could not add a finish to the bundle");
            }
        }
    }

    fn hold_push(&self, device: &str, n: &Notification) -> Result<()> {
        // Several requests of a session are several things to review; everything else
        // has a collapse id per thing it's about.
        let key = match (n.decision_request(), &n.collapse_id) {
            (Some(request), _) => format!("request-{request}"),
            (None, Some(id)) => id.clone(),
            (None, None) => ulid::Ulid::generate().to_string(),
        };
        self.lock().store.hold_push(&HeldPush {
            device: device.to_owned(),
            key,
            category: n.category.unwrap_or_default().to_owned(),
            session: n.session.clone(),
            request: n.request.clone(),
            at_ms: now_ms(),
            tries: 0,
        })
    }

    /// Send each phone the round-up of what's due at `now`, as one push.
    pub(crate) async fn send_due_roundups(self: &Arc<Self>, now: i64) {
        let held = match self.lock().store.held_pushes() {
            Ok(held) if held.is_empty() => return,
            Ok(held) => held,
            Err(error) => {
                tracing::warn!(%error, "could not read held pushes");
                return;
            }
        };
        let devices = match self.lock_store_devices() {
            Ok(devices) => devices,
            Err(error) => {
                tracing::warn!(%error, "listing devices for round-ups");
                return;
            }
        };
        for rows in held.chunk_by(|a, b| a.device == b.device) {
            let id = &rows[0].device;
            let device = devices.iter().find(|d| d.id == *id && !d.revoked);
            if let Err(error) = self.send_roundup(device, rows, now).await {
                tracing::warn!(%error, device = %id, "round-up failed");
            }
        }
    }

    async fn send_roundup(
        self: &Arc<Self>,
        device: Option<&DeviceRecord>,
        held: &[HeldPush],
        now: i64,
    ) -> Result<()> {
        let Some(device) = device else {
            return self.drop_all(held);
        };
        let plan = self.push_plan(&device.id)?;
        let mut due = vec![];
        let mut counts = BTreeMap::new();
        for row in held {
            let Some((category, kind)) = lookup(&row.category) else {
                self.drop_all(std::slice::from_ref(row))?;
                continue;
            };
            let n = held_notification(row, category);
            // An approval that can't wait any longer (the times changed, or an agent now
            // waits behind it) doesn't expire in here.
            if !plan.due(kind, row.at_ms, now)
                && !(kind == AlertKind::Approvals
                    && self.cannot_wait(&n, kind, plan.next_time(now)))
            {
                continue;
            }
            if now - row.at_ms > KEEP_MS
                || row.tries >= MAX_TRIES
                || plan.level(kind) == PushLevel::Never
                || !self.still_matters(device, row, category, &n).await
            {
                self.drop_all(std::slice::from_ref(row))?;
                continue;
            }
            due.push(row.clone());
            *counts.entry(kind).or_insert(0) += 1;
        }
        let Some(body) = headline(&counts) else {
            return Ok(());
        };
        // Not reachable for now: kept until it is, or until it's old.
        let (Some(pusher), Some(token)) = (self.pusher(), &device.push_token) else {
            return Ok(());
        };
        let n = Notification {
            title: "Round-up".into(),
            body,
            session: None,
            category: Some(CATEGORY),
            collapse_id: Some("roundup".into()),
            request: None,
        };
        match pusher.send_to_device(device, token, &n, None).await {
            SendResult::Sent => {
                tracing::info!(device = %device.id, count = due.len(), "round-up sent");
                self.drop_all(&due)
            }
            SendResult::BadToken(why) => {
                tracing::warn!(device = %device.id, %why, "push provider rejected the token; forgetting it");
                self.forget_push_token(device)
            }
            SendResult::Failed(why) => {
                tracing::warn!(device = %device.id, %why, "round-up not sent");
                let mut g = self.lock();
                due.iter().try_for_each(|row| g.store.retry_held(row))
            }
        }
    }

    fn drop_all(&self, held: &[HeldPush]) -> Result<()> {
        let mut g = self.lock();
        held.iter().try_for_each(|row| g.store.drop_held(row))
    }

    /// Whether a held alert still needs this person: the switches, who it's for and what
    /// it's about are all looked up again.
    async fn still_matters(
        self: &Arc<Self>,
        device: &DeviceRecord,
        row: &HeldPush,
        category: &'static str,
        n: &Notification,
    ) -> bool {
        if !wants(device, n.category) || !self.can_receive_push(&device.id, n).await {
            return false;
        }
        let session = |id: &Option<SessionId>| {
            id.as_ref()
                .and_then(|id| self.summary(id).ok().flatten())
                .filter(|s| s.shared)
        };
        match category {
            // As the Inbox shows it: helpers and workers answer other agents.
            "TURN" => session(&row.session).is_some_and(|s| {
                s.status == SessionStatus::Waiting && s.helper_of.is_none() && !s.worker
            }),
            "SHARED" => session(&row.session).is_some_and(|s| s.status != SessionStatus::Done),
            "PERMISSION" | "PERMISSION_REMINDER" | "QUESTION" => {
                match (&row.session, row.request.as_deref()) {
                    (Some(session), Some(request)) => {
                        self.notification_request_open(session, &request.into())
                    }
                    _ => false,
                }
            }
            "ADMIN" => row.request.as_deref().is_some_and(|id| {
                let pending = self.lock().store.pending_admin(Some(id));
                pending.is_ok_and(|p| !p.is_empty())
            }),
            "JOB" => row
                .request
                .as_deref()
                .and_then(|r| r.strip_prefix("job-"))
                .and_then(|id| self.lock().store.job_run(id).ok().flatten())
                .is_some_and(|r| r.run.review.is_none()),
            "DECK" => {
                let daemon = self.clone();
                let id = row.request.clone().unwrap_or_default();
                tokio::task::spawn_blocking(move || {
                    daemon
                        .deck_summary(&id)
                        .is_ok_and(|deck| deck.state == styr_core::deck::DeckState::Open)
                })
                .await
                .unwrap_or(false)
            }
            _ => true,
        }
    }
}

#[cfg(test)]
#[path = "roundup_tests.rs"]
mod tests;
