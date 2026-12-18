use crate::store::Store;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
use styr_core::event::{TimestampMs, now_ms};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, oneshot};

const REPLY_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Default)]
struct LivePhone {
    sockets: usize,
    catch_up: Arc<AsyncMutex<()>>,
}

enum Action {
    Connect {
        at: TimestampMs,
        min_gap_ms: Option<i64>,
        reply: oneshot::Sender<Option<TimestampMs>>,
    },
    Pending(oneshot::Sender<Option<TimestampMs>>),
    Seen(TimestampMs),
    Finish {
        since: TimestampMs,
        // A second socket may read the pending gap as soon as this lease drops.
        _lease: OwnedMutexGuard<()>,
    },
}

/// The live lock only orders enqueueing. SQLite runs on one worker with its own
/// connection, so a busy writer cannot hold up the daemon or a phone's socket.
pub(crate) struct PhonePresence {
    live: Mutex<HashMap<String, LivePhone>>,
    jobs: Option<mpsc::Sender<(String, Action)>>,
}

impl PhonePresence {
    pub(super) fn new(db: Option<PathBuf>) -> Self {
        let jobs = db.and_then(|db| {
            let (send, receive) = mpsc::channel();
            match std::thread::Builder::new()
                .name("phone-presence".into())
                .spawn(move || run(db, receive))
            {
                Ok(_) => Some(send),
                Err(error) => {
                    tracing::warn!(%error, "could not start phone presence worker");
                    None
                }
            }
        });
        Self {
            live: Mutex::default(),
            jobs,
        }
    }

    pub(crate) fn connected(
        &self,
        device: &str,
        at: TimestampMs,
        min_gap: Duration,
    ) -> oneshot::Receiver<Option<TimestampMs>> {
        let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        let phone = live.entry(device.to_owned()).or_default();
        phone.sockets += 1;
        let (reply, receive) = oneshot::channel();
        self.enqueue(
            device,
            Action::Connect {
                at,
                min_gap_ms: (phone.sockets == 1)
                    .then(|| i64::try_from(min_gap.as_millis()).unwrap_or(i64::MAX)),
                reply,
            },
        );
        receive
    }

    pub(crate) fn disconnected(&self, device: &str) {
        let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(phone) = live.get_mut(device) {
            phone.sockets -= 1;
            if phone.sockets == 0 {
                live.remove(device);
                self.enqueue(device, Action::Seen(now_ms()));
            }
        }
    }

    pub(crate) fn seen(&self, device: &str) {
        let live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        if live.contains_key(device) {
            self.enqueue(device, Action::Seen(now_ms()));
        }
    }

    pub(super) fn is_live(&self, device: &str) -> bool {
        self.live
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .contains_key(device)
    }

    pub(super) fn delivery_gate(&self, device: &str) -> Option<Arc<AsyncMutex<()>>> {
        self.live
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(device)
            .map(|phone| phone.catch_up.clone())
    }

    pub(crate) async fn gap_from(
        reply: oneshot::Receiver<Option<TimestampMs>>,
    ) -> Option<TimestampMs> {
        tokio::time::timeout(REPLY_TIMEOUT, reply)
            .await
            .ok()?
            .ok()?
    }

    pub(super) async fn pending_gap(&self, device: &str) -> Option<TimestampMs> {
        let (reply, receive) = oneshot::channel();
        self.enqueue(device, Action::Pending(reply));
        Self::gap_from(receive).await
    }

    pub(super) fn finish(&self, device: &str, since: TimestampMs, lease: OwnedMutexGuard<()>) {
        self.enqueue(
            device,
            Action::Finish {
                since,
                _lease: lease,
            },
        );
    }

    fn enqueue(&self, device: &str, action: Action) {
        if let Some(jobs) = &self.jobs {
            let _ = jobs.send((device.to_owned(), action));
        }
    }
}

fn run(db: PathBuf, jobs: mpsc::Receiver<(String, Action)>) {
    let mut store = match Store::open_presence_writer(&db) {
        Ok(store) => store,
        Err(error) => {
            tracing::warn!(%error, "could not open phone presence store");
            return;
        }
    };
    // Keep a successful delivery in memory if the database could not clear it.
    // A later presence request can retry the clear without resending the card.
    let mut delivered = HashMap::new();
    for (device, action) in jobs {
        let result = match action {
            Action::Connect {
                at,
                min_gap_ms,
                reply,
            } => {
                retry_clear(&store, &mut delivered, &device);
                if let Some(gap) = min_gap_ms
                    && let Err(error) = store.begin_device_connection(&device, at, gap)
                {
                    tracing::warn!(%device, %error, "could not begin phone presence");
                }
                reply_gap(&store, &delivered, &device, reply);
                // The WebSocket handshake has authenticated this device.
                store.touch_device(&device, at)
            }
            Action::Pending(reply) => {
                retry_clear(&store, &mut delivered, &device);
                reply_gap(&store, &delivered, &device, reply);
                Ok(())
            }
            Action::Seen(at) => store.record_device_connection(&device, at),
            Action::Finish { since, _lease } => {
                let result = store.finish_device_gap(&device, since);
                if result.is_err() {
                    delivered.insert(device.clone(), since);
                }
                result
            }
        };
        if let Err(error) = result {
            tracing::warn!(%device, %error, "could not update phone presence");
        }
    }
}

fn retry_clear(store: &Store, delivered: &mut HashMap<String, TimestampMs>, device: &str) {
    if let Some(&since) = delivered.get(device)
        && store.finish_device_gap(device, since).is_ok()
    {
        delivered.remove(device);
    }
}

fn reply_gap(
    store: &Store,
    delivered: &HashMap<String, TimestampMs>,
    device: &str,
    reply: oneshot::Sender<Option<TimestampMs>>,
) {
    match store.pending_device_gap(device) {
        Ok(gap) => {
            let _ = reply.send(gap.filter(|since| delivered.get(device) != Some(since)));
        }
        Err(error) => tracing::warn!(%device, %error, "could not read pending phone gap"),
    }
}
