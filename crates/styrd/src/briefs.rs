//! Goal briefs: the goal of a piece of work in the user's words, kept per lead
//! session. Each save is a new revision, sent as a message from the user to the
//! agents of that work; the brief remembers which revision each of them was sent,
//! so the phone can show who works from an older goal.

use super::{BusMsg, Daemon, now_ms};
use anyhow::{Context, Result, bail, ensure};
use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use styr_core::SessionStatus;
use styr_core::event::{
    EventKind, EventSource, OptionKind, Origin, PermissionOption, PermissionOutcome, ToolInfo,
    ToolKind,
};
use styr_core::ids::{DeviceId, RequestId, SessionId};
use styr_core::ipc::{GoalBudgetDefaults, GoalBudgetEdit, SessionRole, SessionUpdate};
use styr_core::phone::{BriefResendResult, BriefResendSkip, GoalBudget, ServerMsg};
use styr_core::size::TaskSize;
use styr_core::usage::TokenUsage;

pub(crate) use styr_core::event::GOAL_RESERVE_TOOL as RESERVE_TOOL;
type ReserveWait = std::pin::Pin<Box<dyn Future<Output = PermissionOutcome> + Send>>;
const RESERVE_WAIT: Duration = Duration::from_secs(90);
/// Helpers a goal may have running at once (the Lead does not count).
pub(crate) const GOAL_ACTIVE_HELPERS: usize = 2;
/// Sessions a goal may start through agents without the owner.
pub(crate) const GOAL_TOTAL_HELPERS: usize = 8;
/// An idle helper still counts as running for this long after its last update.
const GOAL_IDLE_ACTIVE_MS: i64 = 10 * 60 * 1000;

#[derive(Default)]
pub(super) struct BriefGates(Mutex<HashMap<SessionId, Weak<Mutex<()>>>>);

impl BriefGates {
    fn for_lead(&self, lead: &SessionId) -> Arc<Mutex<()>> {
        let mut gates = self.0.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(gate) = gates.get(lead).and_then(Weak::upgrade) {
            return gate;
        }
        gates.retain(|_, gate| gate.strong_count() > 0);
        let gate = Arc::new(Mutex::new(()));
        gates.insert(lead.clone(), Arc::downgrade(&gate));
        gate
    }
}

pub(crate) const DELIVERY_PREFIX: &str = "goal-brief:";
pub(crate) const RESEND_PREFIX: &str = "goal-brief:resend:";

pub(crate) fn delivery_id(id: &str) -> Option<(SessionId, SessionId, u32)> {
    let parts = id
        .strip_prefix(RESEND_PREFIX)
        .or_else(|| id.strip_prefix(DELIVERY_PREFIX))?;
    serde_json::from_str(parts).ok()
}

const MESSAGE_END: &str = "\n\nWork toward this goal from now on. If it changes what you are doing or have done, say so in your answer.";

fn message_header(rev: u32) -> String {
    let what = if rev == 1 {
        "The user set the goal for this work"
    } else {
        "The user changed the goal for this work"
    };
    format!("{what} (goal brief, revision {rev}). It now reads:\n\n")
}

/// What an agent is told when the goal is set or changed.
fn message(rev: u32, text: &str) -> String {
    format!("{}{text}{MESSAGE_END}", message_header(rev))
}

pub(crate) fn message_text(rev: u32, prompt: &str) -> Option<&str> {
    prompt
        .strip_prefix(&message_header(rev))?
        .strip_suffix(MESSAGE_END)
}

const GOAL_BUDGET_DEFAULTS: &str = "goal_budget_defaults";

fn budget_defaults(store: &super::Store) -> Result<GoalBudgetDefaults> {
    Ok(store
        .meta(GOAL_BUDGET_DEFAULTS)?
        .map(|json| serde_json::from_str(&json))
        .transpose()?
        .unwrap_or_default())
}

fn owner_named_limit(text: &str, cents: i64) -> bool {
    text.match_indices('$').any(|(i, _)| {
        if text[..i].ends_with(|c: char| c.is_alphanumeric() || c == '-') {
            return false;
        }
        let amount = text[i + 1..].trim_start();
        let end = amount
            .find(|c: char| !c.is_ascii_digit() && !matches!(c, '.' | ',' | '_'))
            .unwrap_or(amount.len());
        if amount[end..].starts_with(char::is_alphanumeric) {
            return false;
        }
        let token = amount[..end]
            .strip_suffix(['.', ','])
            .unwrap_or(&amount[..end]);
        let (whole, fraction) = token.split_once('.').unwrap_or((token, ""));
        let Ok(dollars) = (if whole.is_empty() { "0" } else { whole }).parse::<i64>() else {
            return false;
        };
        let fractional_cents = match fraction.len() {
            0 => Some(0),
            1 => fraction.parse::<i64>().ok().map(|digit| digit * 10),
            2 => fraction.parse::<i64>().ok(),
            _ => None,
        };
        dollars
            .checked_mul(100)
            .and_then(|dollars| dollars.checked_add(fractional_cents?))
            == Some(cents)
    })
}

impl Daemon {
    pub(crate) fn briefs_message(&self) -> Result<ServerMsg> {
        Ok(ServerMsg::Briefs {
            briefs: self.lock().store.briefs()?,
        })
    }

    pub(super) fn configure_goal_budget(
        &self,
        edit: Option<GoalBudgetEdit>,
    ) -> Result<GoalBudgetDefaults> {
        let mut g = self.lock();
        if edit == Some(GoalBudgetEdit::Reset) {
            g.store.delete_meta(GOAL_BUDGET_DEFAULTS)?;
            return Ok(GoalBudgetDefaults::default());
        }
        let mut defaults = budget_defaults(&g.store)?;
        if let Some(edit) = edit {
            match edit {
                GoalBudgetEdit::Limit { size, cents } => {
                    ensure!(cents > 0, "Enter a positive goal limit.");
                    match size {
                        TaskSize::Small => defaults.small_cents = cents,
                        TaskSize::Medium => defaults.medium_cents = cents,
                        TaskSize::Large => defaults.large_cents = cents,
                    }
                }
                GoalBudgetEdit::Reserve(percent) => {
                    ensure!(
                        percent <= 100,
                        "Enter a review reserve between 0 and 100 percent."
                    );
                    defaults.reserve_percent = percent;
                }
                GoalBudgetEdit::Reset => unreachable!(),
            }
            g.store
                .set_meta(GOAL_BUDGET_DEFAULTS, &serde_json::to_string(&defaults)?)?;
        }
        Ok(defaults)
    }

    /// The Lead may adopt the latest owner instruction in its own session.
    /// Read the recorded prompt so an agent cannot supply peer text as a goal.
    pub(super) fn adopt_goal(
        &self,
        lead: &SessionId,
        size: TaskSize,
        limit_cents: Option<i64>,
    ) -> Result<(u32, GoalBudget)> {
        let gate = self.brief_gates.for_lead(lead);
        let _save = gate.lock().unwrap_or_else(|p| p.into_inner());
        let mut g = self.lock();
        ensure!(
            g.store
                .session(lead)?
                .is_some_and(|s| s.shared && s.role == Some(SessionRole::Lead)),
            "run this inside a shared Lead session"
        );
        let missing =
            "The latest prompt must be an owner message beginning with 'Take this goal:'.";
        let seq = g.store.last_user_message_seq(lead)?.context(missing)?;
        let event = g
            .store
            .events_since(lead, seq - 1, 1)?
            .pop()
            .context(missing)?;
        let EventKind::UserMessage { text, origin, .. } = event.kind else {
            anyhow::bail!("{missing}");
        };
        let owner = match origin {
            Origin::Terminal => true,
            Origin::Remote(device) if device.as_str() == "cli" => true,
            Origin::Remote(device) => {
                let device = device.as_str();
                g.store.device(device)?.is_some_and(|d| !d.revoked)
                    && (g.store.team_mode()? == super::policy::Mode::Personal
                        || g.store
                            .person_for_device(device)?
                            .is_some_and(|p| p.role == super::policy::Role::Owner))
            }
        };
        ensure!(owner, "{missing}");
        let text = text
            .trim()
            .strip_prefix("Take this goal:")
            .context(missing)?;
        let limit_cents = limit_cents.filter(|&cents| cents > 0 && owner_named_limit(text, cents));
        let defaults = budget_defaults(&g.store)?;
        let budget = GoalBudget {
            limit_cents: Some(limit_cents.unwrap_or_else(|| defaults.limit(size))),
            reserve_percent: defaults.reserve_percent,
        };
        let revision = g
            .store
            .set_brief_with_budget(lead, text, now_ms(), Some((size, budget)))?;
        let budget = g.store.goal_budget(lead)?.unwrap_or(GoalBudget {
            limit_cents: None,
            reserve_percent: GoalBudget::DEFAULT_RESERVE_PERCENT,
        });
        drop(g);
        let _ = self.bus.send(BusMsg::BriefsChanged);
        Ok((revision, budget))
    }

    pub(crate) fn set_goal_budget(
        &self,
        lead: &SessionId,
        limit_cents: Option<i64>,
        reserve_percent: Option<u8>,
    ) -> Result<()> {
        ensure!(
            limit_cents.is_none_or(|limit| limit > 0),
            "Enter a positive goal limit."
        );
        ensure!(
            reserve_percent.is_none_or(|reserve| reserve <= 100),
            "Enter a review reserve between 0 and 100 percent."
        );
        let g = self.lock();
        let lead = g.store.current_goal_lead(lead)?;
        ensure!(
            g.store.session(&lead)?.is_some_and(|s| s.shared),
            "that session isn't shared"
        );
        let reserve_percent = reserve_percent
            .or(g
                .store
                .goal_budget(&lead)?
                .map(|budget| budget.reserve_percent))
            .unwrap_or(GoalBudget::DEFAULT_RESERVE_PERCENT);
        g.store.write_goal_budget(
            &lead,
            GoalBudget {
                limit_cents,
                reserve_percent,
            },
        )?;
        drop(g);
        let _ = self.bus.send(BusMsg::BriefsChanged);
        Ok(())
    }

    fn goal_ancestry<'a>(
        session: &'a SessionId,
        parents: &'a HashMap<SessionId, SessionId>,
    ) -> Vec<&'a SessionId> {
        let mut path = Vec::new();
        let mut current = Some(session);
        while let Some(id) = current {
            if path.contains(&id) {
                break;
            }
            path.push(id);
            current = parents.get(id);
        }
        path
    }

    fn goal_usage(
        store: &mut super::Store,
        prices: &super::tokens::Prices,
        lead: &SessionId,
        parents: &HashMap<SessionId, SessionId>,
        sessions: &[styr_core::ipc::SessionSummary],
    ) -> Result<TokenUsage> {
        let mut members = store.goal_added_members(lead)?;
        members.extend(store.goal_prior_leads(lead)?);
        members.insert(lead.clone());
        let mut rows = Vec::new();
        for session in sessions {
            if Self::goal_ancestry(&session.id, parents)
                .iter()
                .any(|id| members.contains(*id))
            {
                rows.extend(store.summary_token_totals(&session.id, i64::MAX)?);
            }
        }
        Ok(super::tokens::breakdown(prices, rows).0.unwrap_or_default())
    }

    /// The lead of the shared goal whose brief contains the parent. Callers without
    /// a related session, including new sessions from the phone, have no goal.
    pub(super) fn goal_lead_for(&self, parent: &SessionId) -> Result<Option<SessionId>> {
        let parent = self.fresh_successor(parent);
        let sessions = self.summary_list(false, false, false)?.0;
        let parents = Self::goal_parents(&sessions);
        Self::goal_lead_in(&self.lock().store, &parent, &parents)
    }

    /// Refuse an agent-started helper that would break the goal's limits: at most
    /// `GOAL_ACTIVE_HELPERS` helpers running at once and `GOAL_TOTAL_HELPERS`
    /// started in all. Sessions outside a goal are never limited. A helper is
    /// running when it is working or needs approval, or is idle and was updated
    /// within `GOAL_IDLE_ACTIVE_MS`; ended and failed ones are not. The Lead (and
    /// earlier Leads of the goal) never count. Total counts every session the goal
    /// descends into, ended or not.
    pub(super) fn check_goal_helper_limits(self: &Arc<Self>, parent: &SessionId) -> Result<()> {
        let parent = self.fresh_successor(parent);
        let sessions = self.summary_list(true, false, false)?.0;
        let parents = Self::goal_parents(&sessions);
        let (lead, mut skip, added) = {
            let g = self.lock();
            let Some(lead) = Self::goal_lead_in(&g.store, &parent, &parents)? else {
                return Ok(());
            };
            let mut skip: HashSet<SessionId> =
                g.store.goal_prior_leads(&lead)?.into_iter().collect();
            skip.insert(lead.clone());
            let added = g.store.goal_added_members(&lead)?;
            (lead, skip, added)
        };
        skip.insert(lead.clone());
        let now = now_ms();
        let (mut total, mut active) = (0usize, 0usize);
        for s in &sessions {
            if skip.contains(&s.id) {
                continue;
            }
            let descends = Self::goal_ancestry(&s.id, &parents)
                .iter()
                .any(|id| skip.contains(*id));
            if descends {
                total += 1;
            }
            if !(descends || added.contains(&s.id)) {
                continue;
            }
            use styr_core::SessionStatus::*;
            let running = match s.status {
                Working | NeedsApproval => true,
                Waiting => now - s.updated_ms <= GOAL_IDLE_ACTIVE_MS,
                Error | Done => false,
            };
            active += usize::from(running);
        }
        if total >= GOAL_TOTAL_HELPERS {
            self.notify_goal_runaway(&lead);
            bail!("This goal reached {GOAL_TOTAL_HELPERS} helpers; ask the owner.");
        }
        if active >= GOAL_ACTIVE_HELPERS {
            bail!(
                "This goal already has {GOAL_ACTIVE_HELPERS} helpers running. Wait for one to finish, or ask the owner."
            );
        }
        Ok(())
    }

    /// One push per goal, however many launches are refused afterwards.
    fn notify_goal_runaway(self: &Arc<Self>, lead: &SessionId) {
        let key = format!("goal_runaway_notice.{lead}");
        {
            let mut g = self.lock();
            if g.store.meta(&key).ok().flatten().is_some() {
                return;
            }
            if g.store.set_meta(&key, "1").is_err() {
                return;
            }
        }
        let note = crate::push::Notification {
            title: "Goal stopped starting helpers".into(),
            body: format!(
                "The goal has started {GOAL_TOTAL_HELPERS} helpers. Further helpers are refused until you step in."
            ),
            session: Some(lead.clone()),
            category: Some("GOAL_LIMIT"),
            collapse_id: Some(key),
            request: None,
        };
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let daemon = self.clone();
            runtime.spawn(async move {
                daemon.push_to_devices(&note, true).await;
            });
        }
    }

    fn goal_parents(sessions: &[styr_core::ipc::SessionSummary]) -> HashMap<SessionId, SessionId> {
        sessions
            .iter()
            .filter_map(|s| Some((s.id.clone(), s.helper_of.clone()?)))
            .collect()
    }

    fn goal_lead_in(
        store: &super::Store,
        parent: &SessionId,
        parents: &HashMap<SessionId, SessionId>,
    ) -> Result<Option<SessionId>> {
        let path = Self::goal_ancestry(parent, parents);
        for id in path.iter().rev() {
            if store.brief_revision(id)?.is_some() {
                return Ok(Some(store.current_goal_lead(id)?));
            }
        }
        for brief in store.briefs()? {
            if path.iter().any(|id| brief.sent.contains_key(*id)) {
                return Ok(Some(store.current_goal_lead(&brief.session)?));
            }
        }
        Ok(None)
    }

    pub(super) fn stage_goal_reserve<T>(
        self: &Arc<Self>,
        parent: &SessionId,
        stage: impl FnOnce(&mut super::Store, &SessionId, &RequestId, &str, i64) -> Result<T>,
    ) -> Result<Option<(T, ReserveWait)>> {
        if !self.lock().store.has_goal_limits()? {
            return Ok(None);
        }
        let parent = self.fresh_successor(parent);
        let sessions = self.summary_list(false, false, false)?.0;
        let parents = Self::goal_parents(&sessions);
        let prices = self.token_prices();
        let mut g = self.lock();
        let Some(lead) = Self::goal_lead_in(&g.store, &parent, &parents)? else {
            return Ok(None);
        };
        let Some(GoalBudget {
            limit_cents: Some(limit),
            reserve_percent: reserve,
        }) = g.store.goal_budget(&lead)?
        else {
            return Ok(None);
        };
        // Account and register the start against the same locked budget snapshot.
        let spend = Self::goal_usage(&mut g.store, &prices, &lead, &parents, &sessions)?;
        let used = spend.estimated_usd.unwrap_or_default();
        let threshold = limit as f64 * f64::from(100 - reserve) / 10_000.0;
        if !spend.has_unpriced_models
            && used - threshold <= f64::EPSILON * used.max(threshold) * 4.0
        {
            return Ok(None);
        }
        let limit = limit as f64 / 100.0;
        let lead = &lead;
        let session = g
            .store
            .session(lead)?
            .filter(|s| s.shared)
            .context("The goal's lead is no longer shared.")?;
        let (goal, _) = g
            .store
            .brief_revision(lead)?
            .context("The goal is no longer available.")?;
        let title = goal.split_whitespace().collect::<Vec<_>>().join(" ");
        let title = if title.chars().count() > 80 {
            format!("{}…", title.chars().take(80).collect::<String>())
        } else {
            title
        };
        let request = RequestId::generate();
        let options = vec![
            PermissionOption {
                id: "allow".into(),
                kind: OptionKind::AllowOnce,
                label: "Start anyway".into(),
            },
            PermissionOption {
                id: "deny".into(),
                kind: OptionKind::RejectOnce,
                label: "Deny".into(),
            },
        ];
        let amount = if spend.has_unpriced_models {
            format!("${used:.2} of ${limit:.2} (spend partly unknown)")
        } else {
            format!("${used:.2} of ${limit:.2}")
        };
        let title = format!(
            "Goal {title} has used {amount}. Starting another helper would spend the review reserve. Start anyway?"
        );
        let expires = now_ms() + RESERVE_WAIT.as_millis() as i64;
        let start = stage(&mut g.store, lead, &request, &title, expires)?;
        let wait = self.register_permission_wait(
            lead.clone(),
            request.clone(),
            options.clone(),
            RESERVE_WAIT,
            PermissionOutcome::Cancelled,
        );
        let card = EventKind::PermissionRequested {
            request,
            call: None,
            tool: ToolInfo {
                name: RESERVE_TOOL.into(),
                title,
                kind: ToolKind::Other,
                input: serde_json::Value::Null,
                locations: vec![],
            },
            reason: None,
            options,
            expires_at_ms: Some(expires),
            decided_by: None,
        };
        let (_, seqs, _) = self.ingest_current(
            g,
            &SessionUpdate::for_native(session.native),
            EventSource::Daemon,
            vec![card],
            Default::default(),
        )?;
        ensure!(!seqs.is_empty(), "Couldn't open the goal reserve approval.");
        Ok(Some((start, Box::pin(wait))))
    }

    /// Saves `text` as the next revision of `session`'s brief and sends it to each
    /// of `send_to` (as a message from `device`). An unchanged goal isn't sent again
    /// to those who already have it. Returns the agents it couldn't be sent to.
    pub(crate) fn set_brief(
        &self,
        session: &SessionId,
        text: &str,
        send_to: &[SessionId],
        device: DeviceId,
        expected: Option<u32>,
    ) -> Result<Vec<(SessionId, String)>> {
        anyhow::ensure!(
            self.summary(session)?.is_some_and(|s| s.shared),
            "that session isn't shared"
        );
        let gate = self.brief_gates.for_lead(session);
        let _save = gate.lock().unwrap_or_else(|p| p.into_inner());
        let rev = {
            let mut g = self.lock();
            if let Some(expected) = expected {
                let current = g.store.brief_revision(session)?.map_or(0, |(_, rev)| rev);
                ensure!(
                    current == expected,
                    "The goal changed. Reload the brief before saving or adding an agent."
                );
            }
            g.store.set_brief(session, text, now_ms())?
        };
        let mut failed = Vec::new();
        for member in send_to {
            if !self.lock().store.brief_needs_send(session, member, rev)? {
                continue;
            }
            let key = format!(
                "{DELIVERY_PREFIX}{}",
                serde_json::to_string(&(session, member, rev))?
            );
            match self.send_prompt_from(
                member,
                &message(rev, text.trim()),
                device.clone(),
                Some(key),
                false,
            ) {
                Ok(_) => self.lock().store.mark_brief_sent(session, member, rev)?,
                Err(e) => failed.push((member.clone(), format!("{e:#}"))),
            }
        }
        let _ = self.bus.send(BusMsg::BriefsChanged);
        Ok(failed)
    }

    pub(crate) fn resend_brief(
        &self,
        lead: &SessionId,
        device: DeviceId,
        authorize: impl Fn(&SessionId) -> Result<()>,
    ) -> Result<BriefResendResult> {
        let gate = self.brief_gates.for_lead(lead);
        let _save = gate.lock().unwrap_or_else(|p| p.into_inner());
        let summaries = self.summary_list(false, false, false)?.0;
        ensure!(
            summaries.iter().any(|s| &s.id == lead),
            "that session isn't shared"
        );
        let (text, rev, targets) = {
            let g = self.lock();
            let (text, rev) = g
                .store
                .brief_revision(lead)?
                .context("this work has no goal yet")?;
            let mut targets = Vec::new();
            for s in summaries {
                if s.accepts_prompts
                    && s.status != SessionStatus::Done
                    && g.store.was_sent_brief(lead, &s.id)?
                    && g.store.brief_needs_resend(lead, &s.id, rev)?
                {
                    targets.push(s.id);
                }
            }
            (text, rev, targets)
        };
        let mut result = BriefResendResult::default();
        for member in targets {
            if let Err(error) = authorize(&member) {
                result.skipped.push(BriefResendSkip {
                    member,
                    reason: format!("{error:#}"),
                });
                continue;
            }
            let parts = serde_json::to_string(&(lead, &member, rev))?;
            let original = format!("{DELIVERY_PREFIX}{parts}");
            let resend = format!("{RESEND_PREFIX}{parts}");
            let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
            {
                let g = self.lock();
                if !g.store.brief_needs_resend(lead, &member, rev)? {
                    continue;
                }
                if g.store
                    .brief_prompt_in_flight(&member, &original, &resend)?
                {
                    result.awaiting_pickup += 1;
                    continue;
                }
            }
            let working = self
                .pump_state(&member)
                .is_some_and(|(_, status)| status == SessionStatus::Working);
            match self.send_phone_prompt(
                &member,
                &message(rev, &text),
                device.clone(),
                Some(resend),
                false,
            ) {
                Ok(_) => {
                    result.queued += 1;
                    if working {
                        result.waiting += 1;
                    }
                }
                Err(error) => result.skipped.push(BriefResendSkip {
                    member,
                    reason: format!("{error:#}"),
                }),
            }
        }
        let _ = self.bus.send(BusMsg::BriefsChanged);
        Ok(result)
    }

    /// A session started from the phone with its first message as the goal.
    /// Its launch prompt carries revision 1, so it needs no separate goal prompt.
    pub(crate) fn brief_from_start(
        &self,
        lead: &SessionId,
        text: &str,
        members: &[SessionId],
    ) -> Result<()> {
        let gate = self.brief_gates.for_lead(lead);
        let _save = gate.lock().unwrap_or_else(|p| p.into_inner());
        let mut g = self.lock();
        match g.store.brief_revision(lead)? {
            Some((current, 1)) if current == text.trim() => {}
            Some(_) => return Ok(()),
            None => {
                g.store.set_brief(lead, text, now_ms())?;
            }
        }
        for member in members {
            g.store.mark_initial_brief(lead, member, text.trim())?;
        }
        let _ = self.bus.send(BusMsg::BriefsChanged);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::tokens::{Cursor, Sample};
    use crate::store::Store;
    use styr_core::ids::{AgentKind, NativeSessionRef};
    use styr_core::usage::Tokens;

    fn goal_budget_session(d: &Daemon, name: &str, input: u64) -> (NativeSessionRef, SessionId) {
        let native = NativeSessionRef::new(AgentKind::Claude, name);
        let id = d.set_sharing(&native, true).unwrap();
        if input > 0 {
            d.lock()
                .store
                .save_token_samples(
                    &id,
                    &Cursor::default(),
                    &[Sample {
                        key: "usage".into(),
                        turn: 1,
                        model: Some("claude-haiku".into()),
                        at: 1,
                        tokens: Tokens {
                            input,
                            ..Default::default()
                        },
                    }],
                )
                .unwrap();
        }
        (native, id)
    }

    fn usage(d: &Daemon, lead: &SessionId) -> TokenUsage {
        let sessions = d.summary_list(false, false, false).unwrap().0;
        let parents = Daemon::goal_parents(&sessions);
        let prices = d.token_prices();
        Daemon::goal_usage(&mut d.lock().store, &prices, lead, &parents, &sessions).unwrap()
    }

    #[tokio::test]
    async fn goal_budget_sums_descendants_and_keeps_spend_and_settings_across_refresh() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, lead) = goal_budget_session(&d, "lead", 1_100_000);
        let (_, helper) = goal_budget_session(&d, "helper", 1_000_000);
        let (ended_native, ended) = goal_budget_session(&d, "ended grandchild", 1_500_000);
        let (_, added) = goal_budget_session(&d, "added", 600_000);
        let (_, unrelated) = goal_budget_session(&d, "unrelated", 10_000_000);
        d.remember_helper(&lead, AgentKind::Claude, &helper);
        d.remember_helper(&helper, AgentKind::Claude, &ended);
        d.ingest(
            &SessionUpdate::for_native(ended_native),
            EventSource::Hook,
            vec![EventKind::SessionEnded { reason: None }],
        )
        .unwrap();
        d.brief_from_start(&lead, "Ship it", &[lead.clone(), helper.clone(), added])
            .unwrap();
        let spend = usage(&d, &lead);
        assert_eq!(spend.tokens.input, 4_200_000);
        assert!((spend.estimated_usd.unwrap() - 4.20).abs() < 1e-10);
        assert_eq!(usage(&d, &unrelated).estimated_usd, Some(10.0));

        d.set_goal_budget(&lead, Some(500), Some(35)).unwrap();
        let (_, fresh) = goal_budget_session(&d, "replacement lead", 0);
        d.move_fresh_crew(&lead, &fresh, AgentKind::Claude, None)
            .unwrap();
        assert_eq!(d.goal_lead_for(&helper).unwrap(), Some(fresh.clone()));
        let fresh_spend = usage(&d, &fresh);
        assert_eq!(fresh_spend.tokens, spend.tokens);
        assert!((fresh_spend.estimated_usd.unwrap() - 4.20).abs() < 1e-10);
        let brief = d
            .lock()
            .store
            .briefs()
            .unwrap()
            .into_iter()
            .find(|brief| brief.session == fresh)
            .unwrap();
        assert_eq!(brief.prior_leads, [lead.clone()]);
        assert_eq!(
            brief.goal_budget.unwrap(),
            GoalBudget {
                limit_cents: Some(500),
                reserve_percent: 35
            }
        );

        d.set_goal_budget(&lead, None, None).unwrap();
        assert!(!d.lock().store.has_goal_limits().unwrap());
        d.set_goal_budget(&fresh, Some(500), None).unwrap();
        assert_eq!(
            d.lock()
                .store
                .goal_budget(&fresh)
                .unwrap()
                .unwrap()
                .reserve_percent,
            35
        );
    }

    #[tokio::test]
    async fn goal_budget_checks_unknown_spend_and_the_full_reserve() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, lead) = goal_budget_session(&d, "lead", 0);
        let (_, helper) = goal_budget_session(&d, "helper", 0);
        d.remember_helper(&lead, AgentKind::Claude, &helper);
        d.brief_from_start(&lead, "Ship it", &[lead.clone()])
            .unwrap();
        d.set_goal_budget(&lead, Some(500), Some(100)).unwrap();
        assert!(
            d.stage_goal_reserve(&helper, |_, _, _, _, _| -> Result<()> {
                panic!("zero spend is at the threshold")
            })
            .unwrap()
            .is_none()
        );
        let mut sample = Sample {
            key: "usage".into(),
            turn: 1,
            model: Some("claude-haiku".into()),
            at: 1,
            tokens: Tokens {
                input: 1,
                ..Default::default()
            },
        };
        d.lock()
            .store
            .save_token_samples(&helper, &Cursor::default(), std::slice::from_ref(&sample))
            .unwrap();
        let ((anchor, message), wait) = d
            .stage_goal_reserve(&helper, |_, lead, _, message, _| {
                Ok((lead.clone(), message.to_owned()))
            })
            .unwrap()
            .unwrap();
        assert_eq!(anchor, lead);
        assert!(!message.contains("partly unknown"));
        drop(wait);

        d.set_goal_budget(&lead, Some(500), Some(20)).unwrap();
        sample.key = "unpriced".into();
        sample.model = Some("unpriced-fixture".into());
        d.lock()
            .store
            .save_token_samples(&helper, &Cursor::default(), &[sample])
            .unwrap();
        let (message, wait) = d
            .stage_goal_reserve(&helper, |_, _, _, message, _| Ok(message.to_owned()))
            .unwrap()
            .unwrap();
        assert!(message.contains("spend partly unknown"));
        drop(wait);
    }

    #[test]
    fn revisions_count_up_only_when_the_text_changes() {
        let mut store = Store::open_in_memory().unwrap();
        let s = SessionId::new("lead");
        assert_eq!(store.set_brief(&s, "  ship ideas sync ", 1).unwrap(), 1);
        assert_eq!(store.set_brief(&s, "ship ideas sync", 2).unwrap(), 1);
        assert_eq!(
            store
                .set_brief(&s, "ship ideas sync to both Macs", 3)
                .unwrap(),
            2
        );
        assert!(store.set_brief(&s, " ", 4).is_err());
        store
            .mark_brief_sent(&s, &SessionId::new("helper"), 1)
            .unwrap();
        store.mark_brief_sent(&s, &s, 2).unwrap();
        store.mark_brief_sent(&s, &s, 1).unwrap();
        assert!(!store.brief_needs_send(&s, &"unsent".into(), 1).unwrap());
        let briefs = store.briefs().unwrap();
        assert_eq!(briefs.len(), 1);
        assert_eq!(briefs[0].text, "ship ideas sync to both Macs");
        assert_eq!(briefs[0].rev, 2);
        assert_eq!(briefs[0].updated_ms, 3);
        assert_eq!(briefs[0].sent[&SessionId::new("helper")], 1);
        assert_eq!(briefs[0].sent[&s], 2);
    }

    #[test]
    fn the_message_names_the_revision() {
        assert!(message(1, "x").starts_with("The user set the goal"));
        assert!(message(3, "x").contains("revision 3"));
    }

    #[test]
    fn a_launched_goal_tracks_pickup_on_either_side_of_brief_creation() {
        use styr_core::event::{EventKind, EventSource, Origin, TurnEndReason};
        use styr_core::ids::{AgentKind, NativeSessionRef};
        use styr_core::ipc::SessionUpdate;

        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let lead = NativeSessionRef::new(AgentKind::Claude, "started-lead");
        let helper = NativeSessionRef::new(AgentKind::Claude, "starting-helper");
        let lead_id = d.set_sharing(&lead, true).unwrap();
        let helper_id = d.set_sharing(&helper, true).unwrap();
        let reply_to_goal = |native| {
            d.ingest(
                &SessionUpdate::for_native(native),
                EventSource::Hook,
                vec![
                    EventKind::TurnStarted { turn: None },
                    EventKind::UserMessage {
                        text: "The launch goal".into(),
                        origin: Origin::Remote("phone".into()),
                        prompt_id: None,
                    },
                    EventKind::TurnEnded {
                        turn: None,
                        reason: TurnEndReason::EndTurn,
                        last_message: Some("I saw the goal".into()),
                    },
                ],
            )
            .unwrap();
        };
        reply_to_goal(lead);
        d.brief_from_start(
            &lead_id,
            "The launch goal",
            &[lead_id.clone(), helper_id.clone()],
        )
        .unwrap();
        let brief = d.lock().store.briefs().unwrap().remove(0);
        assert_eq!(brief.sent.get(&helper_id), Some(&1));
        let adoption = brief.adoption.unwrap();
        assert_eq!(adoption.picked_up.get(&lead_id), Some(&1));
        assert_eq!(adoption.answered.get(&lead_id), Some(&1));
        assert_eq!(adoption.picked_up.get(&helper_id), None);

        d.ingest(
            &SessionUpdate::for_native(helper.clone()),
            EventSource::Hook,
            vec![EventKind::UserMessage {
                text: "An unrelated phone prompt".into(),
                origin: Origin::Remote("phone".into()),
                prompt_id: None,
            }],
        )
        .unwrap();
        assert!(
            d.lock().store.briefs().unwrap()[0]
                .adoption
                .as_ref()
                .unwrap()
                .picked_up
                .get(&helper_id)
                .is_none()
        );
        reply_to_goal(helper);
        let adoption = d.lock().store.briefs().unwrap().remove(0).adoption.unwrap();
        assert_eq!(adoption.picked_up.get(&helper_id), Some(&1));
        assert_eq!(adoption.answered.get(&helper_id), Some(&1));
    }

    #[tokio::test]
    async fn a_goal_typed_by_a_reattached_wrapper_supersedes_the_waiting_hook_goal() {
        use crate::terminals::TerminalAction;
        use styr_core::event::{EventKind, EventSource};
        use styr_core::ids::{AgentKind, NativeSessionRef};
        use styr_core::ipc::SessionUpdate;

        let d = Daemon::open(Store::open_in_memory().unwrap(), crate::default_adapters()).unwrap();
        let lead = d
            .set_sharing(&NativeSessionRef::new(AgentKind::Claude, "goal-lead"), true)
            .unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "goal-member");
        let member = d.set_sharing(&native, true).unwrap();
        d.ingest(
            &SessionUpdate::for_native(native),
            EventSource::Hook,
            vec![EventKind::TurnStarted { turn: None }],
        )
        .unwrap();
        d.terminals.link_pending(&member, "fake-wrapper");
        assert!(!d.terminals.is_live(&member));
        assert!(
            d.set_brief(
                &lead,
                "First goal",
                std::slice::from_ref(&member),
                "phone".into(),
                None
            )
            .unwrap()
            .is_empty()
        );
        assert_eq!(d.prompts.queued(&member), 1);

        let wrapper = d.terminals.attach("fake-wrapper");
        assert!(
            d.set_brief(
                &lead,
                "Updated goal",
                std::slice::from_ref(&member),
                "phone".into(),
                Some(1)
            )
            .unwrap()
            .is_empty()
        );
        let action = tokio::time::timeout(std::time::Duration::from_secs(2), wrapper)
            .await
            .unwrap()
            .unwrap();
        assert!(matches!(action, TerminalAction::Type(text) if text.contains("Updated goal")));
        assert!(
            d.wait_for_prompt(&member, std::time::Duration::ZERO)
                .await
                .is_none()
        );
    }

    #[test]
    fn an_unshared_lead_is_refused() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        assert!(
            d.set_brief(
                &SessionId::new("nope"),
                "goal",
                &[],
                DeviceId::new("phone"),
                None
            )
            .is_err()
        );
    }

    fn helper_launch(
        parent: &SessionId,
        device: &str,
    ) -> crate::daemon::usage_queue::SessionLaunch {
        let mut launch = crate::daemon::context_packs::pack_launch(
            AgentKind::Claude,
            std::path::Path::new("/nonexistent-goal-limit-test"),
            "task",
        );
        launch.parent = Some(parent.clone());
        launch.device = device.into();
        launch
    }

    fn goal_with_helpers(
        d: &Arc<Daemon>,
        n: usize,
    ) -> (SessionId, Vec<(NativeSessionRef, SessionId)>) {
        let (_, lead) = goal_budget_session(d, "cap-lead", 0);
        d.brief_from_start(&lead, "Ship it", std::slice::from_ref(&lead))
            .unwrap();
        let helpers = (0..n)
            .map(|i| {
                let (native, id) = goal_budget_session(d, &format!("cap-helper-{i}"), 0);
                d.remember_helper(&lead, AgentKind::Claude, &id);
                (native, id)
            })
            .collect();
        (lead, helpers)
    }

    fn end(d: &Daemon, native: &NativeSessionRef) {
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Hook,
            vec![EventKind::SessionEnded { reason: None }],
        )
        .unwrap();
    }

    fn refusal(d: &Arc<Daemon>, lead: &SessionId, device: &str) -> Option<String> {
        d.submit_usage_session(helper_launch(lead, device), false, false)
            .err()
            .map(|e| format!("{e:#}"))
            .filter(|m| m.contains("This goal"))
    }

    #[tokio::test]
    async fn third_concurrent_agent_helper_is_refused_until_one_ends() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (lead, helpers) = goal_with_helpers(&d, 2);
        let device = format!("{}{lead}", crate::peers::AGENT_DEVICE_PREFIX);
        let msg = refusal(&d, &lead, &device).expect("refused");
        assert_eq!(
            msg,
            "This goal already has 2 helpers running. Wait for one to finish, or ask the owner."
        );
        // A helper may not get around the cap by launching from another helper.
        assert!(refusal(&d, &helpers[0].1, &device).is_some());
        end(&d, &helpers[0].0);
        assert!(d.check_goal_helper_limits(&lead).is_ok());
        assert!(refusal(&d, &lead, &device).is_none());
    }

    #[tokio::test]
    async fn owner_launches_ignore_the_goal_limits() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (lead, _) = goal_with_helpers(&d, 8);
        for device in ["cli", "phone-1"] {
            assert!(refusal(&d, &lead, device).is_none(), "{device}");
        }
    }

    #[tokio::test]
    async fn ninth_agent_launch_is_refused_with_one_notice() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (lead, helpers) = goal_with_helpers(&d, 8);
        for (native, _) in &helpers {
            end(&d, native);
        }
        let device = format!("{}{lead}", crate::peers::AGENT_DEVICE_PREFIX);
        let key = format!("goal_runaway_notice.{lead}");
        assert!(d.lock().store.meta(&key).unwrap().is_none());
        for _ in 0..3 {
            let msg = refusal(&d, &lead, &device).expect("refused");
            assert_eq!(msg, "This goal reached 8 helpers; ask the owner.");
        }
        assert!(d.lock().store.meta(&key).unwrap().is_some());
        // Seven started: the eighth is still allowed.
        let d2 = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (lead2, helpers2) = goal_with_helpers(&d2, 7);
        for (native, _) in &helpers2 {
            end(&d2, native);
        }
        assert!(d2.check_goal_helper_limits(&lead2).is_ok());
    }

    #[tokio::test]
    async fn sessions_without_a_goal_are_not_limited() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, parent) = goal_budget_session(&d, "plain-parent", 0);
        for i in 0..10 {
            let (_, id) = goal_budget_session(&d, &format!("plain-{i}"), 0);
            d.remember_helper(&parent, AgentKind::Claude, &id);
        }
        assert!(d.check_goal_helper_limits(&parent).is_ok());
        let device = format!("{}{parent}", crate::peers::AGENT_DEVICE_PREFIX);
        assert!(refusal(&d, &parent, &device).is_none());
    }
}
