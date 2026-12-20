//! Goal briefs: the goal of a piece of work in the user's words, kept per lead
//! session. Each save is a new revision, sent as a message from the user to the
//! agents of that work; the brief remembers which revision each of them was sent,
//! so the phone can show who works from an older goal.

use super::{BusMsg, Daemon, now_ms};
use anyhow::{Context, Result, ensure};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, Weak};
use styr_core::SessionStatus;
use styr_core::ids::{DeviceId, SessionId};
use styr_core::phone::{BriefResendResult, BriefResendSkip, ServerMsg};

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
    use crate::store::Store;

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
