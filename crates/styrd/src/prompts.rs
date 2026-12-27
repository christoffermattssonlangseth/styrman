//! Prompts from the phone, delivered through the agent's background wait hook
//! (Claude: the plugin's async `asyncRewake` Stop hook).
//!
//! Per session there is at most one waiting hook and a FIFO of queued prompts:
//! - a prompt sent while a hook waits is handed to it at once (Claude wakes up);
//! - a prompt sent while the agent is busy is queued and taken by the next wait;
//! - a newer wait, a prompt typed in the terminal, unsharing or the session ending
//!   releases the waiting hook (it exits quietly).

use crate::daemon::Daemon;
use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use styr_core::ids::{DeviceId, SessionId};
use tokio::sync::oneshot;

pub const MAX_PROMPT_CHARS: usize = 32_000;
pub(crate) const PICKUP_GRACE: Duration = Duration::from_secs(60);
pub(crate) const SAVE_ERROR: &str = "Couldn't save the prompt. Try again.";

fn terminal_control(c: char, next: Option<&char>, multiline: bool) -> bool {
    c.is_control()
        && match c {
            '\n' => false,
            '\r' => next != Some(&'\n'),
            '\t' => !multiline,
            _ => true,
        }
}

/// What the agent gets in place of a message longer than `MAX_PROMPT_CHARS`.
pub(crate) fn long_prompt_pointer(path: &std::path::Path) -> String {
    format!(
        "My message was too long to type here, so it's saved in a file. Read all of it and treat it as my message: {}",
        path.display()
    )
}

pub(crate) fn has_terminal_controls(text: &str) -> bool {
    let multiline = text.contains('\n');
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if terminal_control(c, chars.peek(), multiline) {
            return true;
        }
    }
    false
}

pub(crate) fn strip_terminal_controls(text: &mut String) {
    let multiline = text.contains('\n');
    let mut chars = text.chars().peekable();
    let mut plain = String::with_capacity(text.len());
    while let Some(c) = chars.next() {
        if !terminal_control(c, chars.peek(), multiline) {
            plain.push(c);
        }
    }
    *text = plain;
}

pub(crate) fn new_prompt_id() -> String {
    format!("styr:{}", crate::launcher::random_hex())
}

#[derive(Debug, Clone, PartialEq)]
pub struct QueuedPrompt {
    pub text: String,
    pub device: DeviceId,
    pub id: Option<String>,
    pub(crate) app: bool,
    /// SQLite key, kept separate from the optional wire id.
    pub(crate) key: Option<String>,
    /// Late replies must be queued in the same lifecycle that asked for them.
    pub(crate) session_since: Option<u64>,
    /// Only set while delivering a batch, never persisted as one queue entry.
    pub parts: Vec<QueuedPrompt>,
}

impl QueuedPrompt {
    pub(crate) fn is_brief_resend(&self) -> bool {
        self.id
            .as_deref()
            .is_some_and(|id| id.starts_with(crate::daemon::BRIEF_RESEND_PREFIX))
    }

    pub fn new(text: &str, device: DeviceId, id: Option<String>) -> Self {
        Self {
            text: text.to_owned(),
            device,
            id,
            app: false,
            key: None,
            session_since: None,
            parts: vec![],
        }
    }

    pub(crate) fn members(&self) -> &[Self] {
        if self.parts.is_empty() {
            std::slice::from_ref(self)
        } else {
            &self.parts
        }
    }

    pub(crate) fn combine(mut parts: Vec<Self>) -> Self {
        if parts.len() == 1 {
            return parts.pop().unwrap();
        }
        let text = parts
            .iter()
            .map(|p| p.text.as_str())
            .collect::<Vec<_>>()
            .join("\n\n");
        Self {
            text,
            device: parts[0].device.clone(),
            id: None,
            app: false,
            key: None,
            session_since: None,
            parts,
        }
    }

    pub(crate) fn matches_wake(&self, text: &str) -> bool {
        if !text.trim_start().starts_with("<task-notification>")
            || !text.contains("Stop hook blocking error")
        {
            return false;
        }
        let frame = styr_adapter_claude::frame_phone_prompt(&self.text);
        text.match_indices(&frame).any(|(start, _)| {
            text[start + frame.len()..]
                .trim_start()
                .starts_with("</system-reminder>")
        })
    }

    pub fn into_parts(self) -> Vec<Self> {
        if self.parts.is_empty() {
            vec![self]
        } else {
            self.parts
        }
    }
}

/// Keep FIFO order and individual ids. Peer asks and pipeline tasks have their
/// own reply/assignment tracking and must stay separate turns.
pub(crate) fn take_batch(queue: &mut VecDeque<QueuedPrompt>) -> Option<QueuedPrompt> {
    let first = queue.pop_front()?;
    let can_batch = |p: &QueuedPrompt| {
        !p.is_brief_resend()
            && !p
                .device
                .as_str()
                .starts_with(crate::peers::AGENT_DEVICE_PREFIX)
            && p.device.as_str() != crate::daemon::pipeline::DEVICE
            && !crate::daemon::notes::is_handoff_prompt(&p.text)
            && !p.text.trim_start().starts_with('/')
            && p.parts.is_empty()
    };
    if !can_batch(&first) {
        return Some(first);
    }
    let mut len = first.text.len();
    let mut parts = vec![first];
    while let Some(p) = queue.front() {
        if !can_batch(p) || len + p.text.len() + 2 > MAX_PROMPT_CHARS {
            break;
        }
        let p = queue.pop_front().unwrap();
        len += p.text.len() + 2;
        parts.push(p);
    }
    Some(QueuedPrompt::combine(parts))
}

/// Keep resend work behind the user's messages, even after restoring a queue.
pub(crate) fn enqueue_prompt(queue: &mut VecDeque<QueuedPrompt>, prompt: QueuedPrompt) -> usize {
    let index = if prompt.is_brief_resend() {
        queue.len()
    } else {
        queue
            .iter()
            .position(QueuedPrompt::is_brief_resend)
            .unwrap_or(queue.len())
    };
    queue.insert(index, prompt);
    index + 1
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    /// Handed to a waiting hook; the agent is starting on it.
    Delivered,
    /// Queued (position, 1-based) until the agent next stops.
    Queued(usize),
}

type Waiter = (u64, oneshot::Sender<Option<QueuedPrompt>>);

#[derive(Default)]
pub struct Prompts {
    inner: Mutex<Inner>,
    /// A canceled wait can requeue independently of prompt_gate. Serialize it
    /// with a cold-cache queue move so no prompt is cleared from under it.
    pub(crate) delivery_gate: Mutex<()>,
    /// The ids of prompts recently taken, and what became of them: a phone that
    /// lost its connection before hearing back sends a prompt again with the same
    /// id, and it must not reach the agent twice.
    seen: Mutex<HashMap<SessionId, VecDeque<(String, Delivery)>>>,
}

/// How many prompt ids are remembered.
const SEEN_IDS: usize = 256;

#[derive(Default)]
struct Inner {
    queues: HashMap<SessionId, VecDeque<QueuedPrompt>>,
    waiters: HashMap<SessionId, Waiter>,
    /// Sent to a StopWait hook, waiting for Claude to report the wake-up.
    offered: HashMap<SessionId, VecDeque<(tokio::time::Instant, QueuedPrompt)>>,
    next_gen: u64,
}

impl Prompts {
    fn lock(&self) -> std::sync::MutexGuard<'_, Inner> {
        self.inner.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// `send` the prompt with this id unless it was taken before (then: what became
    /// of it). One at a time, so two copies arriving together can't both go.
    pub fn once(
        &self,
        session: &SessionId,
        id: &str,
        send: impl FnOnce() -> anyhow::Result<Delivery>,
    ) -> anyhow::Result<Delivery> {
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        if let Some((_, delivery)) = seen
            .get(session)
            .and_then(|ids| ids.iter().find(|(key, _)| key == id))
        {
            return Ok(*delivery);
        }
        let delivery = send()?;
        let ids = seen.entry(session.clone()).or_default();
        if ids.len() >= SEEN_IDS {
            ids.pop_front();
        }
        ids.push_back((id.to_owned(), delivery));
        Ok(delivery)
    }

    /// Remember the position of a prompt restored from disk.
    pub fn remember(&self, session: &SessionId, id: &str, delivery: Delivery) {
        let _ = self.once(session, id, || Ok(delivery));
    }

    pub(crate) fn forget_reviewed(&self, session: &SessionId, prompt: &QueuedPrompt) {
        let mut seen = self.seen.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(ids) = seen.get_mut(session) {
            ids.retain(|(id, _)| {
                !prompt
                    .members()
                    .iter()
                    .any(|part| part.id.as_ref() == Some(id))
            });
        }
    }

    pub fn submit(&self, session: &SessionId, prompt: QueuedPrompt) -> Delivery {
        let mut g = self.lock();
        let prompt = match g.waiters.remove(session) {
            Some((_, tx)) => match tx.send(Some(prompt)) {
                Ok(()) => return Delivery::Delivered,
                Err(back) => back.expect("sent Some"),
            },
            None => prompt,
        };
        let q = g.queues.entry(session.clone()).or_default();
        Delivery::Queued(enqueue_prompt(q, prompt))
    }

    /// Queue a held group as a unit; an already waiting hook takes the batch.
    pub fn submit_many(&self, session: &SessionId, prompts: Vec<QueuedPrompt>) {
        let mut g = self.lock();
        let queue = g.queues.entry(session.clone()).or_default();
        for prompt in prompts {
            enqueue_prompt(queue, prompt);
        }
        if let Some((_, tx)) = g.waiters.remove(session) {
            if let Some(p) = g.queues.get_mut(session).and_then(take_batch) {
                if let Err(Some(back)) = tx.send(Some(p)) {
                    let q = g.queues.entry(session.clone()).or_default();
                    for p in back.into_parts().into_iter().rev() {
                        q.push_front(p);
                    }
                }
            } else {
                let _ = tx.send(None);
            }
        }
    }

    pub fn remove_prompt(&self, session: &SessionId, id: &str) {
        let mut g = self.lock();
        if let Some(queue) = g.queues.get_mut(session) {
            queue.retain(|p| p.id.as_deref() != Some(id));
        }
    }

    pub fn is_waiting(&self, session: &SessionId) -> bool {
        self.lock().waiters.contains_key(session)
    }

    /// Let a waiting hook go without a prompt.
    pub fn release(&self, session: &SessionId) {
        if let Some((_, tx)) = self.lock().waiters.remove(session) {
            let _ = tx.send(None);
        }
    }

    /// Release the waiter and drop queued prompts (unshared / ended).
    pub fn clear(&self, session: &SessionId) {
        self.release(session);
        let mut g = self.lock();
        g.queues.remove(session);
        g.offered.remove(session);
    }

    pub(crate) fn snapshot(&self, session: &SessionId) -> Vec<QueuedPrompt> {
        self.lock()
            .queues
            .get(session)
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub(crate) fn clear_queued(&self, session: &SessionId) {
        self.lock().queues.remove(session);
    }

    pub fn queued(&self, session: &SessionId) -> usize {
        self.lock().queues.get(session).map_or(0, VecDeque::len)
    }

    fn take_queued(&self, session: &SessionId) -> Option<QueuedPrompt> {
        take_batch(self.lock().queues.get_mut(session)?)
    }

    pub(crate) fn offer(&self, session: &SessionId, prompt: QueuedPrompt) {
        let mut g = self.lock();
        let offers = g.offered.entry(session.clone()).or_default();
        offers.retain(|(at, _)| at.elapsed() < PICKUP_GRACE);
        offers.push_back((tokio::time::Instant::now(), prompt));
    }

    pub(crate) fn claim_wake(&self, session: &SessionId, text: &str) -> Option<QueuedPrompt> {
        let mut g = self.lock();
        let offered = g.offered.get_mut(session)?;
        let index = offered.iter().position(|(_, p)| p.matches_wake(text))?;
        offered.remove(index).map(|(_, p)| p)
    }

    pub(crate) fn has_offered(&self, session: &SessionId) -> bool {
        self.lock()
            .offered
            .get(session)
            .is_some_and(|q| q.iter().any(|(at, _)| at.elapsed() < PICKUP_GRACE))
    }

    pub(crate) fn requeue_front(&self, session: &SessionId, p: QueuedPrompt) {
        let _delivery = self.delivery_gate.lock().unwrap_or_else(|p| p.into_inner());
        let mut g = self.lock();
        let q = g.queues.entry(session.clone()).or_default();
        for p in p.into_parts().into_iter().rev() {
            if p.is_brief_resend() {
                q.push_back(p);
            } else {
                q.push_front(p);
            }
        }
    }

    fn register(&self, session: &SessionId, hold: bool) -> (u64, oneshot::Receiver<Option<QueuedPrompt>>) {
        let (tx, rx) = oneshot::channel();
        let mut g = self.lock();
        g.next_gen += 1;
        let generation = g.next_gen;
        if let Some((_, old)) = g.waiters.remove(session) {
            let _ = old.send(None); // only the newest wait for a session stays
        }
        // A prompt can arrive between checking the queue and registering the hook.
        // Take it while holding the same lock used to install the waiter.
        if let Some(prompt) = g.queues.get_mut(session).filter(|_| !hold).and_then(take_batch) {
            let _ = tx.send(Some(prompt));
        } else {
            g.waiters.insert(session.clone(), (generation, tx));
        }
        (generation, rx)
    }

    fn unregister(&self, session: &SessionId, generation: u64) {
        let mut g = self.lock();
        if g.waiters
            .get(session)
            .is_some_and(|(gen_, _)| *gen_ == generation)
        {
            g.waiters.remove(session);
        }
    }
}

/// Unregisters on drop and puts back a prompt that arrived as the wait was cancelled.
struct WaitGuard<'a> {
    daemon: &'a Daemon,
    session: SessionId,
    generation: u64,
    rx: oneshot::Receiver<Option<QueuedPrompt>>,
}

impl Drop for WaitGuard<'_> {
    fn drop(&mut self) {
        self.daemon
            .prompts
            .unregister(&self.session, self.generation);
        if let Ok(Some(p)) = self.rx.try_recv() {
            let _gate = self
                .daemon
                .prompt_gate
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            if let Some(p) = self.daemon.still_waiting_prompt(&self.session, p) {
                self.daemon.prompts.requeue_front(&self.session, p);
            }
        }
    }
}

impl Daemon {
    /// Wait for the next phone prompt for `session` (or take a queued one).
    pub async fn wait_for_prompt(
        self: &Arc<Self>,
        session: &SessionId,
        timeout: Duration,
    ) -> Option<QueuedPrompt> {
        let (generation, rx) = {
            let _gate = self.prompt_gate.lock().unwrap_or_else(|p| p.into_inner());
            // A paused helper keeps what is queued until it is resumed.
            let paused = self.circles_paused(session);
            if self.prompts.queued(session) != 0 && !paused {
                self.hold_queued_cache_locked(session, false);
            }
            while !paused && let Some(p) = self.prompts.take_queued(session) {
                if let Some(p) = self.still_waiting_prompt(session, p) {
                    return Some(p);
                }
            }
            // Prompts meant for a terminal wrapper that has gone away come this way.
            if !paused && !self.terminals.is_live(session) {
                if !self.terminals.queued(session).is_empty() {
                    self.hold_queued_cache_locked(session, true);
                }
                while let Some(p) = self.terminals.take_queued(session) {
                    if let Some(p) = self.still_waiting_prompt(session, p) {
                        return Some(p);
                    }
                }
            }
            self.prompts.register(session, paused)
        };
        self.wake_pipeline();
        let mut guard = WaitGuard {
            daemon: self,
            session: session.clone(),
            generation,
            rx,
        };
        match tokio::time::timeout(timeout, &mut guard.rx).await {
            Ok(Ok(p)) => p,
            _ => None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(t: &str) -> QueuedPrompt {
        QueuedPrompt::new(t, "d".into(), None)
    }

    #[test]
    fn slash_commands_are_never_batched() {
        let mut q: VecDeque<_> =
            [p("a"), p("/model x"), p("b"), p("  /clear"), p("c"), p("d")].into();
        let mut out = vec![];
        while let Some(x) = take_batch(&mut q) {
            out.push(x.text);
        }
        assert_eq!(out, ["a", "/model x", "b", "  /clear", "c\n\nd"]);
    }

    /// A prompt waiting for its agent is still there after styrd restarts; one for
    /// a session that ended meanwhile isn't put back.
    #[tokio::test]
    async fn a_queued_prompt_survives_a_restart() {
        use crate::store::Store;
        use styr_core::event::EventSource;
        use styr_core::ids::{AgentKind, NativeSessionRef};
        use styr_core::ipc::SessionUpdate;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("styrd.sqlite");
        let native = NativeSessionRef::new(AgentKind::Claude, "n");
        let session = {
            let d = Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
            d.ingest(
                &SessionUpdate::for_native(native.clone()),
                EventSource::Daemon,
                vec![],
            )
            .unwrap();
            let s = d.set_sharing(&native, true).unwrap();
            d.send_prompt(&s, "run the tests", "phone".into(), Some("p1".into()))
                .unwrap();
            d.send_prompt(&s, "then commit", "phone".into(), None)
                .unwrap();
            assert_eq!(Store::open(&db).unwrap().queued_prompts().unwrap().len(), 2);
            s
        };
        let d = Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
        assert_eq!(d.prompts.queued(&session), 2, "put back after the restart");
        // The phone sending it again (it never heard back): not taken twice.
        d.send_prompt(&session, "run the tests", "phone".into(), Some("p1".into()))
            .unwrap();
        assert_eq!(d.prompts.queued(&session), 2);
        let first = d
            .wait_for_prompt(&session, Duration::from_millis(10))
            .await
            .unwrap();
        assert_eq!(
            (first.text.as_str(), first.id.as_deref()),
            ("run the tests\n\nthen commit", None)
        );
        assert_eq!(first.parts[0].id.as_deref(), Some("p1"));
        // A hook receiving the batch does not remove its persisted entries.
        assert_eq!(Store::open(&db).unwrap().queued_prompts().unwrap().len(), 2);
        // Ended meanwhile: not put back, and no longer kept.
        d.set_sharing(&native, false).unwrap();
        drop(d);
        let d = Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
        assert_eq!(d.prompts.queued(&session), 0);
        assert!(
            Store::open(&db)
                .unwrap()
                .queued_prompts()
                .unwrap()
                .is_empty()
        );
    }

    /// No longer shared: nothing still waits to be typed into its terminal, here or
    /// on disk.
    #[test]
    fn unsharing_drops_what_waits_for_the_terminal() {
        use crate::store::Store;
        use styr_core::event::EventSource;
        use styr_core::ids::{AgentKind, NativeSessionRef};
        use styr_core::ipc::SessionUpdate;
        let tmp = tempfile::tempdir().unwrap();
        let db = tmp.path().join("styrd.sqlite");
        let d = Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "t");
        d.ingest(
            &SessionUpdate::for_native(native.clone()),
            EventSource::Daemon,
            vec![],
        )
        .unwrap();
        let s = d.set_sharing(&native, true).unwrap();
        d.terminals.link(&s, "wrap");
        d.send_prompt(&s, "typed later", "phone".into(), Some("p1".into()))
            .unwrap();
        assert_eq!(Store::open(&db).unwrap().queued_prompts().unwrap().len(), 1);
        d.set_sharing(&native, false).unwrap();
        assert!(d.terminals.queued(&s).is_empty());
        assert!(
            Store::open(&db)
                .unwrap()
                .queued_prompts()
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn queue_then_take_in_order() {
        let ps = Prompts::default();
        let s = SessionId::from("S");
        assert_eq!(ps.submit(&s, p("a")), Delivery::Queued(1));
        assert_eq!(ps.submit(&s, p("b")), Delivery::Queued(2));
        let batch = ps.take_queued(&s).unwrap();
        assert_eq!(batch.text, "a\n\nb");
        assert_eq!(batch.parts, vec![p("a"), p("b")]);
        assert_eq!(ps.queued(&s), 0);
        ps.clear(&s);
        assert_eq!(ps.queued(&s), 0);
    }

    #[test]
    fn a_newer_wait_releases_the_older() {
        let ps = Prompts::default();
        let s = SessionId::from("S");
        let (_, mut old) = ps.register(&s, false);
        let (_, mut new) = ps.register(&s, false);
        assert_eq!(old.try_recv(), Ok(None), "old waiter released");
        assert_eq!(ps.submit(&s, p("hi")), Delivery::Delivered);
        assert_eq!(new.try_recv(), Ok(Some(p("hi"))));
    }

    #[test]
    fn a_prompt_for_a_vanished_waiter_is_queued() {
        let ps = Prompts::default();
        let s = SessionId::from("S");
        let (_, rx) = ps.register(&s, false);
        drop(rx);
        assert_eq!(ps.submit(&s, p("hi")), Delivery::Queued(1));
    }

    #[test]
    fn registering_takes_a_prompt_that_arrived_before_the_waiter() {
        let ps = Prompts::default();
        let s = SessionId::from("S");
        assert!(ps.take_queued(&s).is_none());
        assert_eq!(ps.submit(&s, p("first")), Delivery::Queued(1));
        let (_, mut waiter) = ps.register(&s, false);
        assert_eq!(waiter.try_recv(), Ok(Some(p("first"))));
        assert_eq!(ps.queued(&s), 0);
    }
}
