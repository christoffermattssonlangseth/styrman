//! Goal briefs: the goal of a piece of work in the user's words, kept per lead
//! session. Each save is a new revision, sent as a message from the user to the
//! agents of that work; the brief remembers which revision each of them was sent,
//! so the phone can show who works from an older goal.

use super::{BusMsg, Daemon, now_ms};
use anyhow::Result;
use styr_core::ids::{DeviceId, SessionId};
use styr_core::phone::ServerMsg;

/// What an agent is told when the goal is set or changed.
fn message(rev: u32, text: &str) -> String {
    let what = if rev == 1 {
        "The user set the goal for this work"
    } else {
        "The user changed the goal for this work"
    };
    format!(
        "{what} (goal brief, revision {rev}). It now reads:\n\n{text}\n\nWork toward this goal from now on. If it changes what you are doing or have done, say so in your answer."
    )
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
    ) -> Result<Vec<(SessionId, String)>> {
        anyhow::ensure!(
            self.summary(session)?.is_some_and(|s| s.shared),
            "that session isn't shared"
        );
        let rev = self.lock().store.set_brief(session, text, now_ms())?;
        let sent = self
            .lock()
            .store
            .briefs()?
            .into_iter()
            .find(|b| &b.session == session)
            .map(|b| b.sent)
            .unwrap_or_default();
        let mut failed = Vec::new();
        for member in send_to {
            if sent.get(member).is_some_and(|r| *r >= rev) {
                continue;
            }
            match self.send_prompt(member, &message(rev, text.trim()), device.clone(), None) {
                Ok(_) => self.lock().store.mark_brief_sent(session, member, rev)?,
                Err(e) => failed.push((member.clone(), format!("{e:#}"))),
            }
        }
        let _ = self.bus.send(BusMsg::BriefsChanged);
        Ok(failed)
    }

    /// A session started from the phone with its first message as the goal: revision 1
    /// of `lead`'s brief, already in the hands of `members` (their first message is
    /// that text, so it isn't sent again).
    pub(crate) fn brief_from_start(
        &self,
        lead: &SessionId,
        text: &str,
        members: &[SessionId],
    ) -> Result<()> {
        let rev = self.lock().store.set_brief(lead, text, now_ms())?;
        for member in members {
            self.lock().store.mark_brief_sent(lead, member, rev)?;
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
    fn an_unshared_lead_is_refused() {
        let d = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        assert!(
            d.set_brief(&SessionId::new("nope"), "goal", &[], DeviceId::new("phone"))
                .is_err()
        );
    }
}
