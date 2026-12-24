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
    /// Every mark (tests).
    #[cfg(test)]
    pub(crate) fn done_message(&self) -> Result<ServerMsg> {
        Ok(ServerMsg::DoneMarks {
            marks: self.lock().store.done_marks()?,
        })
    }

    /// The marks `device` may see: shared sessions only, and in team mode only those a
    /// non-owner shares a workspace with.
    pub(crate) fn done_message_for(&self, device: &str) -> Result<ServerMsg> {
        let person = self.person_for_device(device);
        let member = person.as_ref().filter(|p| p.role != crate::policy::Role::Owner);
        let g = self.lock();
        let mut marks = g.store.done_marks()?;
        marks.retain(|m| Self::checkout_session_visible(&g.store, &m.session, member).unwrap_or(false));
        Ok(ServerMsg::DoneMarks { marks })
    }

    /// Mark the turn that finished at `turn_ms` Done. A turn newer than the
    /// session's last answer is refused (a phone's clock or state is wrong).
    pub(crate) fn mark_done(
        &self,
        session: &SessionId,
        turn_ms: i64,
        failed_run: Option<&str>,
    ) -> Result<()> {
        let changed = {
            let inner = self.lock();
            let rec = inner.store.session(session)?;
            let Some(rec) = rec else {
                anyhow::bail!("unknown session {session}");
            };
            let spoke = rec.spoke_ms.unwrap_or(rec.created_ms);
            ensure!(turn_ms <= spoke, "that answer is not finished yet");
            inner.store.set_done_mark(session, turn_ms, failed_run, now_ms())?
        };
        if changed {
            let _ = self.bus.send(BusMsg::DoneChanged);
        }
        Ok(())
    }

    pub(crate) fn undo_done(&self, session: &SessionId, turn_ms: Option<i64>) -> Result<()> {
        let changed = self.lock().store.clear_done_mark(session, turn_ms)?;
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
        d.mark_done(&id, turn, None).unwrap();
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
        d.mark_done(&id, turn, None).unwrap();
        d.mark_done(&id, turn - 10, None).unwrap();
        assert_eq!(marks(&d)[0].turn_ms, turn);
        assert!(d.mark_done(&id, turn + 1_000_000, None).is_err());
        assert!(d.mark_done(&SessionId::from("nope"), 1, None).is_err());
    }

    #[test]
    fn undo_removes_the_mark() {
        let d = daemon();
        let id = session(&d);
        d.mark_done(&id, spoke(&d, &id), None).unwrap();
        assert_eq!(marks(&d).len(), 1);
        d.undo_done(&id, None).unwrap();
        assert!(marks(&d).is_empty());
    }

    #[test]
    fn undo_of_an_older_turn_keeps_a_newer_mark() {
        let d = daemon();
        let id = session(&d);
        end_turn(&d, "done-test");
        let first = spoke(&d, &id);
        std::thread::sleep(std::time::Duration::from_millis(3));
        end_turn(&d, "done-test");
        let second = spoke(&d, &id);
        assert!(second > first);
        d.mark_done(&id, first, None).unwrap();
        d.mark_done(&id, second, None).unwrap();
        // Phone A undoes its turn-1 mark: the turn-2 mark stays.
        d.undo_done(&id, Some(first)).unwrap();
        assert_eq!(marks(&d)[0].turn_ms, second);
        d.undo_done(&id, Some(second)).unwrap();
        assert!(marks(&d).is_empty());
    }

    #[test]
    fn a_mark_remembers_the_failed_run_and_a_new_one_replaces_it() {
        let d = daemon();
        let id = session(&d);
        end_turn(&d, "done-test");
        let turn = spoke(&d, &id);
        d.mark_done(&id, turn, Some("run1")).unwrap();
        assert_eq!(marks(&d)[0].failed_run.as_deref(), Some("run1"));
        d.mark_done(&id, turn, Some("run2")).unwrap();
        assert_eq!(marks(&d)[0].failed_run.as_deref(), Some("run2"));
    }

    #[test]
    fn marks_for_unshared_sessions_are_not_sent_to_a_device() {
        let d = daemon();
        let id = session(&d);
        d.mark_done(&id, spoke(&d, &id), None).unwrap();
        let count = |d: &Daemon| match d.done_message_for("nobody").unwrap() {
            ServerMsg::DoneMarks { marks } => marks.len(),
            _ => unreachable!(),
        };
        assert_eq!(count(&d), 1);
        d.set_sharing(&NativeSessionRef::new(AgentKind::Claude, "done-test"), false)
            .unwrap();
        assert_eq!(count(&d), 0);
    }
}
