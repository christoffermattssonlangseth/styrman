//! Goal briefs: the goal of a piece of work in the user's words, kept per lead
//! session. Each save is a new revision, sent as a message from the user to the
//! agents of that work; the brief remembers which revision each of them was sent,
//! so the phone can show who works from an older goal.

use super::{BusMsg, Daemon, now_ms};
use anyhow::{Context, Result, ensure};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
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

#[derive(Default)]
pub(super) struct BriefGates(Mutex<HashMap<SessionId, Weak<Mutex<()>>>>);

impl BriefGates {
    pub(super) fn for_lead(&self, lead: &SessionId) -> Arc<Mutex<()>> {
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

/// Answers offered on a review-reserve card.
pub(super) fn reserve_options() -> Vec<PermissionOption> {
    vec![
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
    ]
}

/// Whether a goal's spend is past its reserve line. Unpriced spend counts as past it.
pub(super) fn reserve_needed(used: f64, unpriced: bool, limit_cents: i64, reserve: u8) -> bool {
    let threshold = limit_cents as f64 * f64::from(100 - reserve) / 10_000.0;
    unpriced || used > threshold
}

pub(super) struct GoalSnapshot {
    pub(super) sessions: Vec<styr_core::ipc::SessionSummary>,
    pub(super) parents: HashMap<SessionId, SessionId>,
    pub(super) prices: Arc<super::tokens::Prices>,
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
        let g = self.lock();
        let mut briefs = g.store.briefs()?;
        // Every phone gets every goal; in a team, what its helpers ran stays in their
        // sessions and the audit log.
        if g.store.team_mode()? == super::policy::Mode::Team {
            for permit in briefs.iter_mut().filter_map(|b| b.permit.as_mut()) {
                permit.recent.clear();
            }
        }
        Ok(ServerMsg::Briefs { briefs })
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
        self.close_goal_report(lead, revision);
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

    pub(crate) fn goal_ancestry<'a>(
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

    /// The goal's sessions: its lead, earlier leads, added members and all
    /// their helpers.
    pub(super) fn goal_sessions<'a>(
        store: &super::Store,
        lead: &SessionId,
        parents: &HashMap<SessionId, SessionId>,
        sessions: &'a [styr_core::ipc::SessionSummary],
    ) -> Result<Vec<&'a SessionId>> {
        let mut members = store.goal_added_members(lead)?;
        members.extend(store.goal_prior_leads(lead)?);
        members.insert(lead.clone());
        Ok(sessions
            .iter()
            .filter(|session| {
                Self::goal_ancestry(&session.id, parents)
                    .iter()
                    .any(|id| members.contains(*id))
            })
            .map(|session| &session.id)
            .collect())
    }

    pub(super) fn goal_usage(
        store: &mut super::Store,
        prices: &super::tokens::Prices,
        lead: &SessionId,
        parents: &HashMap<SessionId, SessionId>,
        sessions: &[styr_core::ipc::SessionSummary],
    ) -> Result<TokenUsage> {
        let mut rows = Vec::new();
        for session in Self::goal_sessions(store, lead, parents, sessions)? {
            rows.extend(store.summary_token_totals(session, i64::MAX)?);
        }
        Ok(super::tokens::breakdown(prices, rows).0.unwrap_or_default())
    }

    /// What the goal led by `lead` (helpers included) has spent so far.
    pub(super) fn goal_spend(&self, lead: &SessionId) -> Result<TokenUsage> {
        let sessions = self.summary_list(false, false, false)?.0;
        let parents = Self::goal_parents(&sessions);
        let prices = self.token_prices();
        let mut g = self.lock();
        Self::goal_usage(&mut g.store, &prices, lead, &parents, &sessions)
    }

    /// The lead of the shared goal whose brief contains the parent. Callers without
    /// a related session, including new sessions from the phone, have no goal.
    pub(super) fn goal_lead_for(&self, parent: &SessionId) -> Result<Option<SessionId>> {
        let parent = self.fresh_successor(parent);
        let sessions = self.summary_list(false, false, false)?.0;
        let parents = Self::goal_parents(&sessions);
        Self::goal_lead_in(&self.lock().store, &parent, &parents)
    }

    pub(crate) fn goal_parents(sessions: &[styr_core::ipc::SessionSummary]) -> HashMap<SessionId, SessionId> {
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

    /// The sessions, parents and prices a goal's spend is worked out from. Take it
    /// before locking the store.
    pub(super) fn goal_snapshot(&self) -> Result<GoalSnapshot> {
        let sessions = self.summary_list(false, false, false)?.0;
        let parents = Self::goal_parents(&sessions);
        let prices = self.token_prices();
        Ok(GoalSnapshot {
            sessions,
            parents,
            prices,
        })
    }

    pub(super) fn stage_goal_reserve<T>(
        self: &Arc<Self>,
        parent: &SessionId,
        stage: impl FnOnce(&mut super::Store, &SessionId, &RequestId, &str) -> Result<T>,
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
        let options = reserve_options();
        let amount = if spend.has_unpriced_models {
            format!("${used:.2} of ${limit:.2} (spend partly unknown)")
        } else {
            format!("${used:.2} of ${limit:.2}")
        };
        let title = format!(
            "Goal {title} has used {amount}. Starting another helper would spend the review reserve. Start anyway?"
        );
        // No timer: the card waits in the Inbox until the owner answers or the goal ends.
        let start = stage(&mut g.store, lead, &request, &title)?;
        let wait = self.register_permission_wait(
            lead.clone(),
            request.clone(),
            options.clone(),
            None,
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
            expires_at_ms: None,
            decided_by: None,
            command_comparison: None,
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
        self.close_goal_report(session, rev);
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
            d.stage_goal_reserve(&helper, |_, _, _, _| -> Result<()> {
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
            .stage_goal_reserve(&helper, |_, lead, _, message| {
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
            .stage_goal_reserve(&helper, |_, _, _, message| Ok(message.to_owned()))
            .unwrap()
            .unwrap();
        assert!(message.contains("spend partly unknown"));
        drop(wait);
    }

    #[test]
    fn reserve_line_counts_unpriced_spend_past_the_reserve_share() {
        // A $5.00 limit with a 20% reserve puts the line at $4.00.
        assert!(!reserve_needed(3.9, false, 500, 20));
        assert!(reserve_needed(4.2, false, 500, 20));
        assert!(reserve_needed(0.0, true, 500, 20));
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
}
