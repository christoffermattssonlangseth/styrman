//! Done marks: clearing a finished answer from the Inbox is saved on the Mac against
//! the exact turn (the session's `spoke_ms`), so every device the owner uses shows it
//! cleared. The mark hides that turn only: a later reply or question moves `spoke_ms`
//! and shows again, and a title change does not. Apps never hide a pending decision
//! with a mark.

use super::{BusMsg, Daemon};
use anyhow::{Result, ensure};
use styr_core::event::now_ms;
use styr_core::ids::SessionId;
use styr_core::phone::ServerMsg;

impl Daemon {
    pub(crate) fn done_message(&self) -> Result<ServerMsg> {
        Ok(ServerMsg::DoneMarks {
            marks: self.lock().store.done_marks()?,
        })
    }

    /// Mark the turn that finished at `turn_ms` Done. A turn newer than the
    /// session's last answer is refused (a phone's clock or state is wrong).
    pub(crate) fn mark_done(&self, session: &SessionId, turn_ms: i64) -> Result<()> {
        let changed = {
            let inner = self.lock();
            let rec = inner.store.session(session)?;
            let Some(rec) = rec else {
                anyhow::bail!("unknown session {session}");
            };
            let spoke = rec.spoke_ms.unwrap_or(rec.created_ms);
            ensure!(turn_ms <= spoke, "that answer is not finished yet");
            inner.store.set_done_mark(session, turn_ms, now_ms())?
        };
        if changed {
            let _ = self.bus.send(BusMsg::DoneChanged);
        }
        Ok(())
    }

    pub(crate) fn undo_done(&self, session: &SessionId) -> Result<()> {
        let changed = self.lock().store.clear_done_mark(session)?;
        if changed {
            let _ = self.bus.send(BusMsg::DoneChanged);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::Store;
    use styr_core::event::{EventKind, EventSource, TurnEndReason};
    use styr_core::ids::{AgentKind, NativeSessionRef};
    use styr_core::ipc::SessionUpdate;

    fn daemon() -> std::sync::Arc<Daemon> {
        Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap()
    }

    fn session(d: &Daemon) -> SessionId {
        let native = NativeSessionRef::new(AgentKind::Claude, "done-test");
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        d.set_sharing(&native, true).unwrap()
    }

    fn end_turn(d: &Daemon, native: &str) {
        let update = SessionUpdate::for_native(NativeSessionRef::new(AgentKind::Claude, native));
        d.ingest(
            &update,
            EventSource::Daemon,
            vec![EventKind::TurnEnded {
                turn: None,
                reason: TurnEndReason::EndTurn,
                last_message: Some("done".into()),
            }],
        )
        .unwrap();
    }

    fn marks(d: &Daemon) -> Vec<styr_core::phone::DoneMark> {
        match d.done_message().unwrap() {
            ServerMsg::DoneMarks { marks } => marks,
            other => panic!("{other:?}"),
        }
    }

    fn spoke(d: &Daemon, id: &SessionId) -> i64 {
        let rec = d.lock().store.session(id).unwrap().unwrap();
        rec.spoke_ms.unwrap_or(rec.created_ms)
    }

    #[test]
    fn mark_names_the_turn_and_a_new_reply_moves_past_it() {
        let d = daemon();
        let id = session(&d);
        end_turn(&d, "done-test");
        let turn = spoke(&d, &id);
        d.mark_done(&id, turn).unwrap();
        assert_eq!(marks(&d)[0].turn_ms, turn);
        // A later answer moves spoke_ms past the mark, so apps show it again.
        std::thread::sleep(std::time::Duration::from_millis(3));
        end_turn(&d, "done-test");
        assert!(spoke(&d, &id) > marks(&d)[0].turn_ms);
    }

    #[test]
    fn older_marks_never_replace_newer_and_future_turns_are_refused() {
        let d = daemon();
        let id = session(&d);
        end_turn(&d, "done-test");
        let turn = spoke(&d, &id);
        d.mark_done(&id, turn).unwrap();
        d.mark_done(&id, turn - 10).unwrap();
        assert_eq!(marks(&d)[0].turn_ms, turn);
        assert!(d.mark_done(&id, turn + 1_000_000).is_err());
        assert!(d.mark_done(&SessionId::from("nope"), 1).is_err());
    }

    #[test]
    fn undo_removes_the_mark() {
        let d = daemon();
        let id = session(&d);
        d.mark_done(&id, spoke(&d, &id)).unwrap();
        assert_eq!(marks(&d).len(), 1);
        d.undo_done(&id).unwrap();
        assert!(marks(&d).is_empty());
    }
}
