//! Bounds unattended peer messaging across turns and across sessions.

use crate::peers::AGENT_DEVICE_PREFIX;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;
use std::time::{Duration, Instant};
use styr_core::event::{EventKind, EventSource, Origin};
use styr_core::ids::SessionId;

/// Messages in either direction before either session needs a human prompt.
pub(crate) const PAIR_LIMIT: usize = 8;
/// Messages one session may send in a rolling day.
pub(crate) const SENDER_LIMIT: usize = 60;
/// Messages all sessions may send in a rolling day.
pub(crate) const GLOBAL_LIMIT: usize = 200;
/// Window for both daily caps, measured with a monotonic clock.
const DAY: Duration = Duration::from_secs(24 * 60 * 60);

type Pair = (SessionId, SessionId);

fn pair(a: &SessionId, b: &SessionId) -> Pair {
    if a < b {
        (a.clone(), b.clone())
    } else {
        (b.clone(), a.clone())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Limit {
    Pair,
    Sender,
    Global,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Stop {
    pub(crate) limit: Limit,
    pub(crate) notify: bool,
}

struct Exchange {
    generation: u64,
    count: usize,
    notified: bool,
}

struct Message {
    at: Instant,
    sender: SessionId,
    serial: u64,
}

#[derive(Debug)]
struct Ticket {
    serial: u64,
    exchange: Option<(Pair, u64)>,
}

#[derive(Default)]
struct Counters {
    serial: u64,
    pairs: HashMap<Pair, Exchange>,
    recent: VecDeque<Message>,
    notified_senders: HashSet<SessionId>,
    notified_global: bool,
}

impl Counters {
    fn admit(
        &mut self,
        sender: &SessionId,
        target: Option<&SessionId>,
        now: Instant,
    ) -> Result<Ticket, Stop> {
        let pair = target.map(|target| pair(sender, target));
        if let Some(exchange) = pair.as_ref().and_then(|pair| self.pairs.get_mut(pair))
            && exchange.count >= PAIR_LIMIT
        {
            return Err(Stop {
                limit: Limit::Pair,
                notify: !std::mem::replace(&mut exchange.notified, true),
            });
        }
        while self
            .recent
            .front()
            .is_some_and(|message| now.duration_since(message.at) >= DAY)
        {
            if let Some(expired) = self.recent.pop_front() {
                self.notified_senders.remove(&expired.sender);
            }
            self.notified_global = false;
        }
        if self.recent.len() >= GLOBAL_LIMIT {
            return Err(Stop {
                limit: Limit::Global,
                notify: !std::mem::replace(&mut self.notified_global, true),
            });
        }
        if self
            .recent
            .iter()
            .filter(|message| &message.sender == sender)
            .count()
            >= SENDER_LIMIT
        {
            return Err(Stop {
                limit: Limit::Sender,
                notify: self.notified_senders.insert(sender.clone()),
            });
        }

        self.serial += 1;
        let serial = self.serial;
        self.recent.push_back(Message {
            at: now,
            sender: sender.clone(),
            serial,
        });
        let exchange = pair.map(|pair| {
            let generation = self.record_pair(pair.clone());
            (pair, generation)
        });
        Ok(Ticket { serial, exchange })
    }

    fn record_pair(&mut self, pair: Pair) -> u64 {
        let exchange = self.pairs.entry(pair).or_insert(Exchange {
            generation: self.serial,
            count: 0,
            notified: false,
        });
        exchange.count += 1;
        exchange.generation
    }

    fn refund(&mut self, ticket: Ticket) {
        if let Some(index) = self
            .recent
            .iter()
            .position(|message| message.serial == ticket.serial)
            && let Some(message) = self.recent.remove(index)
        {
            self.notified_senders.remove(&message.sender);
            self.notified_global = false;
        }
        if let Some((pair, generation)) = ticket.exchange
            && let Some(exchange) = self.pairs.get_mut(&pair)
            && exchange.generation == generation
        {
            exchange.count -= 1;
            exchange.notified = false;
            if exchange.count == 0 {
                self.pairs.remove(&pair);
            }
        }
    }

    fn human_input(&mut self, session: &SessionId) {
        self.pairs.retain(|(a, b), _| a != session && b != session);
    }
}

#[derive(Default)]
pub(crate) struct Runaway(Mutex<Counters>);

impl Runaway {
    fn counters(&self) -> std::sync::MutexGuard<'_, Counters> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub(crate) fn admit(
        &self,
        sender: &SessionId,
        target: Option<&SessionId>,
    ) -> Result<Admission<'_>, Stop> {
        let mut counters = self.counters();
        let ticket = counters.admit(sender, target, Instant::now())?;
        Ok(Admission {
            guard: self,
            ticket: Some(ticket),
        })
    }

    /// The daily caps already accounted for the ask that starts a helper. Now
    /// that it has an ID, count its first message toward the pair too.
    pub(crate) fn initial_message(&self, sender: &SessionId, target: &SessionId) {
        let mut counters = self.counters();
        counters.serial += 1;
        counters.record_pair(pair(sender, target));
    }

    pub(crate) fn observe(&self, session: &SessionId, source: EventSource, kind: &EventKind) {
        let EventKind::UserMessage { origin, .. } = kind else {
            return;
        };
        let human = match origin {
            Origin::Terminal => source == EventSource::Hook,
            Origin::Remote(device) => {
                let device = device.as_str();
                !device.starts_with(AGENT_DEVICE_PREFIX)
                    && !matches!(device, "pipeline" | "jobs" | "night" | "checks" | "lead-wait")
            }
        };
        if human {
            self.counters().human_input(session);
        }
    }
}

/// Reserve space before sending so concurrent attempts cannot exceed a cap.
pub(crate) struct Admission<'a> {
    guard: &'a Runaway,
    ticket: Option<Ticket>,
}

impl Admission<'_> {
    pub(crate) fn commit(mut self) {
        self.ticket = None;
    }
}

impl Drop for Admission<'_> {
    fn drop(&mut self) {
        if let Some(ticket) = self.ticket.take() {
            self.guard.counters().refund(ticket);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pair_counts_both_directions_and_only_human_input_rearms_it() {
        let guard = Runaway::default();
        let a = SessionId::from("a");
        let b = SessionId::from("b");
        let c = SessionId::from("c");
        let current = Instant::now();
        let remote = |device: &str| EventKind::UserMessage {
            text: "hello".into(),
            origin: Origin::Remote(device.into()),
            prompt_id: None,
        };
        for person in [&a, &b] {
            for _ in 0..PAIR_LIMIT / 2 {
                guard.counters().admit(&a, Some(&b), current).unwrap();
                guard.counters().admit(&b, Some(&a), current).unwrap();
            }
            guard.observe(&a, EventSource::Hook, &remote("agent:b"));
            guard.observe(&b, EventSource::Daemon, &remote("pipeline"));
            guard.observe(&c, EventSource::Hook, &remote("phone"));
            for notify in [true, false] {
                assert_eq!(
                    guard.counters().admit(&b, Some(&a), current).unwrap_err(),
                    Stop {
                        limit: Limit::Pair,
                        notify
                    },
                );
            }
            guard.counters().admit(&c, Some(&a), current).unwrap();
            guard.observe(person, EventSource::Hook, &remote("phone"));
        }
    }

    #[test]
    fn daily_sender_cap_slides_and_human_input_does_not_clear_it() {
        let mut counters = Counters::default();
        let a = SessionId::from("a");
        let b = SessionId::from("b");
        let now = Instant::now();
        let later = now + Duration::from_secs(60);

        counters.admit(&a, Some(&b), now).unwrap();
        for _ in 1..SENDER_LIMIT {
            counters.human_input(&b);
            counters.admit(&a, Some(&b), later).unwrap();
        }
        counters.human_input(&a);
        for notify in [true, false] {
            assert_eq!(
                counters
                    .admit(&a, None, now + DAY - Duration::from_secs(1))
                    .unwrap_err(),
                Stop {
                    limit: Limit::Sender,
                    notify
                },
            );
        }
        counters.admit(&b, Some(&a), now + DAY).unwrap();
        counters.admit(&a, None, now + DAY).unwrap();
        assert_eq!(
            counters.admit(&a, None, now + DAY).unwrap_err(),
            Stop {
                limit: Limit::Sender,
                notify: true
            },
        );
    }

    #[test]
    fn global_cap_counts_across_sessions_and_rearms_when_the_window_moves() {
        let mut counters = Counters::default();
        let now = Instant::now();
        let later = now + Duration::from_secs(60);
        let target = SessionId::from("target");
        let new_sender = SessionId::from("new");
        counters.admit(&new_sender, None, now).unwrap();
        for i in 1..GLOBAL_LIMIT {
            let sender = SessionId::from(format!("sender-{i}"));
            counters.admit(&sender, Some(&target), later).unwrap();
        }
        counters.human_input(&target);
        for notify in [true, false] {
            assert_eq!(
                counters
                    .admit(&new_sender, Some(&target), later)
                    .unwrap_err(),
                Stop {
                    limit: Limit::Global,
                    notify
                },
            );
        }
        counters
            .admit(&new_sender, Some(&target), now + DAY)
            .unwrap();
        assert_eq!(
            counters
                .admit(&new_sender, Some(&target), now + DAY)
                .unwrap_err(),
            Stop {
                limit: Limit::Global,
                notify: true
            },
        );
    }

    #[tokio::test]
    async fn daily_limits_refuse_peer_requests_and_warn_both_sessions_once() {
        use crate::{Daemon, store::Store};
        use styr_core::event::Level;
        use styr_core::ids::{AgentKind, NativeSessionRef};
        use styr_core::ipc::{Request, Response, SessionUpdate};

        let daemon = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let shared_session = |name| {
            let native = NativeSessionRef::new(AgentKind::Claude, name);
            daemon
                .ingest(
                    &SessionUpdate::for_native(native.clone()),
                    EventSource::Hook,
                    vec![],
                )
                .unwrap();
            let id = daemon.set_sharing(&native, true).unwrap();
            daemon.terminals.link(&id, name);
            id
        };
        let a = shared_session("alpha");
        let b = shared_session("beta");
        let guard = &daemon.peer_state.runaway;
        let now = Instant::now();
        for _ in 0..SENDER_LIMIT {
            guard.counters().admit(&a, None, now).unwrap();
        }
        let send = |launch: &str, session: &SessionId| {
            daemon.handle_as_test_owner(Request::SendPeerPrompt {
                session: session.clone(),
                text: "thanks".into(),
                launch_id: launch.into(),
            })
        };
        for _ in 0..2 {
            let response = send("alpha", &b).await;
            assert!(matches!(
                response, Response::Error { message }
                if message.starts_with("stopped: ") && message.contains("60-message limit")
            ));
        }

        for i in SENDER_LIMIT..GLOBAL_LIMIT {
            let sender = SessionId::from(format!("sender-{i}"));
            guard.counters().admit(&sender, None, now).unwrap();
        }
        for _ in 0..2 {
            let response = send("beta", &a).await;
            assert!(matches!(
                response, Response::Error { message }
                if message.starts_with("stopped: ") && message.contains("200-message limit")
            ));
        }
        for session in [a, b] {
            let events = daemon.events(&session, 0, 100).unwrap();
            let warnings: Vec<_> = events
                .iter()
                .filter_map(|event| match &event.kind {
                    EventKind::Notice {
                        level: Level::Warning,
                        text,
                    } => Some(text.as_str()),
                    _ => None,
                })
                .collect();
            assert_eq!(warnings.len(), 2);
            assert!(warnings[0].contains("60-message limit"));
            assert!(warnings[1].contains("200-message limit"));
        }
    }

    #[test]
    fn failed_delivery_refunds_its_slot_without_undoing_a_human_reset() {
        let guard = Runaway::default();
        let a = SessionId::from("a");
        let b = SessionId::from("b");
        guard.initial_message(&a, &b);
        let failed = guard.admit(&b, Some(&a)).unwrap();
        guard.counters().human_input(&a);
        for _ in 0..PAIR_LIMIT {
            guard.admit(&a, Some(&b)).unwrap().commit();
        }
        drop(failed);
        assert!(matches!(
            guard.admit(&b, Some(&a)),
            Err(Stop {
                limit: Limit::Pair,
                ..
            })
        ));
        assert_eq!(guard.counters().recent.len(), PAIR_LIMIT);

        let c = SessionId::from("c");
        drop(guard.admit(&a, Some(&c)).unwrap());
        assert!(!guard.counters().pairs.contains_key(&pair(&a, &c)));
    }
}
