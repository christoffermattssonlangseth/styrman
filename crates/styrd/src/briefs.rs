//! Goal briefs: the goal of a piece of work in the user's words, kept per lead
//! session. Each save is a new revision, sent as a message from the user to the
//! agents of that work; the brief remembers which revision each of them was sent,
//! so the phone can show who works from an older goal.

use super::{BusMsg, Daemon, now_ms};
use anyhow::{Context, Result, ensure};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;
use styr_core::SessionStatus;
use styr_core::event::{
    EventKind, EventSource, OptionKind, PermissionOption, PermissionOutcome, ToolInfo, ToolKind,
};
use styr_core::ids::{DeviceId, RequestId, SessionId};
use styr_core::ipc::SessionUpdate;
use styr_core::phone::{BriefResendResult, BriefResendSkip, GoalBudget, ServerMsg};
use styr_core::usage::TokenUsage;

pub(crate) const RESERVE_TOOL: &str = "Goal review reserve";
const RESERVE_WAIT: Duration = Duration::from_secs(90);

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

impl Daemon {
    pub(crate) fn briefs_message(&self) -> Result<ServerMsg> {
        Ok(ServerMsg::Briefs {
            briefs: self.lock().store.briefs()?,
        })
    }

    pub(crate) fn set_goal_budget(
        &self,
        lead: &SessionId,
        limit_cents: Option<i64>,
        reserve_percent: Option<u8>,
    ) -> Result<()> {
        let reserve_percent = reserve_percent.unwrap_or(GoalBudget::DEFAULT_RESERVE_PERCENT);
        ensure!(
            limit_cents.is_none_or(|limit| limit > 0),
            "Enter a positive goal limit."
        );
        ensure!(
            reserve_percent <= 100,
            "Enter a review reserve between 0 and 100 percent."
        );
        let g = self.lock();
        ensure!(
            g.store.session(lead)?.is_some_and(|s| s.shared),
            "that session isn't shared"
        );
        g.store.write_goal_budget(
            lead,
            GoalBudget {
                limit_cents,
                reserve_percent,
            },
        )?;
        drop(g);
        let _ = self.bus.send(BusMsg::BriefsChanged);
        Ok(())
    }

    fn goal_usage(&self, lead: &SessionId) -> Result<TokenUsage> {
        let sessions = self.summary_list(false, false, false)?.0;
        let prices = self.token_prices();
        let mut g = self.lock();
        let added = g.store.goal_added_members(lead)?;
        let mut rows = Vec::new();
        // Match BriefModel.members. Ended sessions are still in the shared list.
        for s in sessions {
            if &s.id == lead || s.helper_of.as_ref() == Some(lead) || added.contains(&s.id) {
                rows.extend(g.store.summary_token_totals(&s.id, i64::MAX)?);
            }
        }
        Ok(super::tokens::breakdown(&prices, rows)
            .0
            .unwrap_or_default())
    }

    pub(super) fn check_goal_reserve(self: &Arc<Self>, lead: &SessionId) -> Result<()> {
        let lead = self.fresh_successor(lead);
        if self.lock().store.goal_budget(&lead)?.is_none() {
            return Ok(());
        }
        let used = self.goal_usage(&lead)?.estimated_usd.unwrap_or_default();
        let g = self.lock();
        let Some((limit, reserve)) = g.store.goal_budget(&lead)? else {
            return Ok(());
        };
        let limit_usd = limit as f64 / 100.0;
        let threshold = limit as f64 * f64::from(100 - reserve) / 10_000.0;
        if used - threshold <= f64::EPSILON * used.max(threshold) * 4.0 {
            return Ok(());
        }
        let wait = self.open_goal_reserve(g, &lead, used, limit_usd)?;
        // The shared session launcher runs on a blocking worker, including when
        // the usage queue rechecks a start after its provider's usage window resets.
        match tokio::runtime::Handle::current().block_on(wait) {
            PermissionOutcome::Selected {
                kind: OptionKind::AllowOnce,
                ..
            } => Ok(()),
            PermissionOutcome::Selected {
                kind: OptionKind::RejectOnce,
                ..
            } => {
                anyhow::bail!(
                    "Helper start refused. The owner denied spending the goal's review reserve."
                )
            }
            _ => anyhow::bail!(
                "Helper start refused. Spending the goal's review reserve needs the owner's approval."
            ),
        }
    }

    fn open_goal_reserve(
        self: &Arc<Self>,
        g: std::sync::MutexGuard<'_, super::Inner>,
        lead: &SessionId,
        used: f64,
        limit: f64,
    ) -> Result<impl Future<Output = PermissionOutcome> + use<>> {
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
                title: format!(
                    "Goal {title} has used ${used:.2} of ${limit:.2}. Starting another helper would spend the review reserve. Start anyway?"
                ),
                kind: ToolKind::Other,
                input: serde_json::Value::Null,
                locations: vec![],
            },
            reason: None,
            options,
            expires_at_ms: Some(now_ms() + RESERVE_WAIT.as_millis() as i64),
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
        Ok(wait)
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

    #[test]
    fn goal_budget_sums_the_lead_helpers_and_added_members() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, lead) = goal_budget_session(&d, "lead", 1_100_000);
        let (_, helper) = goal_budget_session(&d, "helper", 1_000_000);
        let (ended_native, ended) = goal_budget_session(&d, "ended", 1_500_000);
        let (_, added) = goal_budget_session(&d, "added", 600_000);
        let (_, unrelated) = goal_budget_session(&d, "unrelated", 10_000_000);
        d.remember_helper(&lead, AgentKind::Claude, &helper);
        d.remember_helper(&lead, AgentKind::Claude, &ended);
        d.ingest(
            &SessionUpdate::for_native(ended_native),
            EventSource::Hook,
            vec![EventKind::SessionEnded { reason: None }],
        )
        .unwrap();
        d.brief_from_start(&lead, "Ship it", &[lead.clone(), helper, added])
            .unwrap();
        let spend = d.goal_usage(&lead).unwrap();
        assert_eq!(spend.tokens.input, 4_200_000);
        assert!((spend.estimated_usd.unwrap() - 4.20).abs() < 1e-10);
        assert_eq!(d.goal_usage(&unrelated).unwrap().estimated_usd, Some(10.0));
    }

    #[tokio::test]
    async fn goal_budget_gates_each_helper_start_at_the_reserve() {
        use crate::daemon::usage_queue::SessionLaunch;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use styr_core::size::SizeChoice;

        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (_, lead) = goal_budget_session(&d, "lead", 4_200_000);
        d.brief_from_start(&lead, "Ship it", std::slice::from_ref(&lead))
            .unwrap();
        let opens = Arc::new(AtomicUsize::new(0));
        let start = || {
            let d = d.clone();
            let opens = opens.clone();
            let launch = SessionLaunch {
                agent: AgentKind::Claude,
                cwd: "/tmp".into(),
                prompt: None,
                parent: Some(lead.clone()),
                workspace: None,
                worktree: false,
                base: None,
                ladder_minutes: None,
                ladder_commit: None,
                size: Default::default(),
                size_prompt: None,
                routed: Some((
                    AgentKind::Claude,
                    SizeChoice::explicit(AgentKind::Claude, None, None),
                )),
                device: "cli".into(),
                owner: None,
                goal: false,
                compare: None,
                area: None,
                include_handoffs: true,
                background: None,
                pack_notice: None,
                detached: false,
                read_only: false,
                role: None,
            };
            tokio::task::spawn_blocking(move || {
                d.launch_usage_session_with(launch, None, |_, _, _, _, _| {
                    let number = opens.fetch_add(1, Ordering::SeqCst);
                    Ok(goal_budget_session(&d, &format!("helper-{number}"), 0).1)
                })
            })
        };
        let mut bus = d.subscribe();
        assert!(
            start().await.unwrap().is_ok(),
            "an unlimited goal starts immediately"
        );
        d.set_goal_budget(&lead, Some(600), None).unwrap();
        assert!(start().await.unwrap().is_ok(), "spend is below the reserve");
        d.set_goal_budget(&lead, Some(525), None).unwrap();
        assert!(start().await.unwrap().is_ok(), "spend equals the threshold");
        d.set_goal_budget(&lead, Some(500), None).unwrap();

        for (answer, expected_opens) in [("allow", 4), ("deny", 4)] {
            let pending = start();
            let request = tokio::time::timeout(Duration::from_secs(3), async {
                loop {
                    if let BusMsg::Event(event) = bus.recv().await.unwrap()
                        && let EventKind::PermissionRequested {
                            request,
                            tool,
                            options,
                            ..
                        } = event.kind
                    {
                        assert_eq!(event.session, lead);
                        assert_eq!(tool.name, RESERVE_TOOL);
                        assert!(tool.title.contains("Goal Ship it has used $4.20 of $5.00"));
                        assert_eq!(
                            options.iter().map(|o| o.id.as_str()).collect::<Vec<_>>(),
                            ["allow", "deny"]
                        );
                        break request;
                    }
                }
            })
            .await
            .unwrap();
            assert!(!pending.is_finished());
            assert_eq!(
                opens.load(Ordering::SeqCst),
                expected_opens - usize::from(answer == "allow")
            );
            d.answer_permission(&lead, &request, answer, "fake-phone".into())
                .await
                .unwrap();
            let result = pending.await.unwrap();
            if answer == "allow" {
                assert_eq!(d.helper_of(&result.unwrap()).as_ref(), Some(&lead));
            } else {
                assert!(
                    result
                        .unwrap_err()
                        .to_string()
                        .contains("owner denied spending")
                );
            }
            assert_eq!(opens.load(Ordering::SeqCst), expected_opens);
            assert!(!d.request_open(&lead, &request));
        }
        d.set_goal_budget(&lead, None, None).unwrap();
        assert!(
            start().await.unwrap().is_ok(),
            "clearing the limit removes the gate"
        );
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
