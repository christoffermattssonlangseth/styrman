use crate::store::Store;
use crate::store::catch_up::{Gap, PresenceStamp};
use rusqlite::ErrorCode;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use styr_core::event::{TimestampMs, now_ms};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, oneshot};

const REPLY_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Default)]
struct LivePhone {
    sockets: usize,
    disconnected: Option<Instant>,
    catch_up: Arc<AsyncMutex<()>>,
}

#[derive(Default)]
struct Live {
    phones: HashMap<String, LivePhone>,
    cursor: Option<Store>,
}

enum Update {
    Connect {
        stamp: PresenceStamp,
        min_gap_ms: Option<i64>,
        elapsed_qualifies: Option<bool>,
        reply: oneshot::Sender<Option<Gap>>,
    },
    Seen(PresenceStamp),
}

enum Action {
    Presence(Update),
    Pending(oneshot::Sender<Option<Gap>>),
    Finish {
        gap: Gap,
        // A second socket may read the pending gap as soon as this lease drops.
        _lease: OwnedMutexGuard<()>,
    },
}

/// Order transitions and capture the committed event cursor with a no-wait WAL
/// read. Presence writes run on their own worker, even when SQLite is busy.
pub(crate) struct PhonePresence {
    live: Mutex<Live>,
    jobs: Option<mpsc::Sender<(String, Action)>>,
}

impl Live {
    fn stamp(&self, at_ms: TimestampMs) -> PresenceStamp {
        let cursor = self
            .cursor
            .as_ref()
            .and_then(|store| match store.presence_cursor() {
                Ok(cursor) => Some(cursor),
                Err(error) => {
                    tracing::warn!(%error, "could not capture phone presence cursor");
                    None
                }
            });
        PresenceStamp { at_ms, cursor }
    }
}

impl PhonePresence {
    pub(super) fn new(db: Option<PathBuf>) -> Self {
        let cursor = db
            .as_deref()
            .and_then(|db| match Store::open_presence_cursor(db) {
                Ok(store) => Some(store),
                Err(error) => {
                    tracing::warn!(%error, "could not open phone presence cursor");
                    None
                }
            });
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
            live: Mutex::new(Live {
                phones: HashMap::new(),
                cursor,
            }),
            jobs,
        }
    }

    pub(crate) fn connected(
        &self,
        device: &str,
        at: TimestampMs,
        min_gap: Duration,
    ) -> oneshot::Receiver<Option<Gap>> {
        self.connected_at(device, at, Instant::now(), min_gap)
    }

    fn connected_at(
        &self,
        device: &str,
        at: TimestampMs,
        instant: Instant,
        min_gap: Duration,
    ) -> oneshot::Receiver<Option<Gap>> {
        let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        let stamp = live.stamp(at);
        let phone = live.phones.entry(device.to_owned()).or_default();
        let first = phone.sockets == 0;
        phone.sockets += 1;
        let (reply, receive) = oneshot::channel();
        self.enqueue(
            device,
            Action::Presence(Update::Connect {
                stamp,
                min_gap_ms: first.then(|| i64::try_from(min_gap.as_millis()).unwrap_or(i64::MAX)),
                elapsed_qualifies: phone
                    .disconnected
                    .take()
                    .map(|since| instant.saturating_duration_since(since) >= min_gap),
                reply,
            }),
        );
        receive
    }

    pub(crate) fn disconnected(&self, device: &str) {
        self.disconnected_at(device, now_ms(), Instant::now());
    }

    fn disconnected_at(&self, device: &str, at: TimestampMs, instant: Instant) {
        let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(phone) = live.phones.get_mut(device) {
            phone.sockets -= 1;
            if phone.sockets == 0 {
                phone.disconnected = Some(instant);
                self.enqueue(device, Action::Presence(Update::Seen(live.stamp(at))));
            }
        }
    }

    pub(crate) fn seen(&self, device: &str) {
        let live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        if live
            .phones
            .get(device)
            .is_some_and(|phone| phone.sockets > 0)
        {
            self.enqueue(device, Action::Presence(Update::Seen(live.stamp(now_ms()))));
        }
    }

    pub(super) fn is_live(&self, device: &str) -> bool {
        self.live
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .phones
            .get(device)
            .is_some_and(|phone| phone.sockets > 0)
    }

    pub(super) fn delivery_gate(&self, device: &str) -> Option<Arc<AsyncMutex<()>>> {
        self.live
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .phones
            .get(device)
            .filter(|phone| phone.sockets > 0)
            .map(|phone| phone.catch_up.clone())
    }

    pub(crate) async fn gap_from(
        reply: &mut oneshot::Receiver<Option<Gap>>,
    ) -> Result<Option<Gap>, tokio::time::error::Elapsed> {
        Ok(tokio::time::timeout(REPLY_TIMEOUT, reply)
            .await?
            .ok()
            .flatten())
    }

    pub(super) async fn pending_gap(&self, device: &str) -> Option<Gap> {
        let (reply, receive) = oneshot::channel();
        self.enqueue(device, Action::Pending(reply));
        receive.await.ok().flatten()
    }

    pub(super) fn finish(&self, device: &str, gap: Gap, lease: OwnedMutexGuard<()>) {
        self.enqueue(device, Action::Finish { gap, _lease: lease });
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
    // A later presence request can retry a failed clear without resending the card.
    let mut delivered = HashMap::new();
    let mut deferred = HashMap::new();
    for (device, action) in jobs {
        match action {
            Action::Presence(update) => {
                update_presence(&mut store, &mut deferred, &mut delivered, &device, update);
            }
            Action::Pending(reply) => {
                retry_clear(&store, &mut delivered, &device);
                reply_gap(&store, &delivered, &device, reply);
            }
            Action::Finish { gap, _lease } => {
                if let Err(error) = retry_busy(|| store.finish_device_gap(&device, gap)) {
                    delivered.insert(device.clone(), gap);
                    tracing::warn!(%device, %error, "could not clear delivered phone gap");
                }
            }
        }
    }
}

fn update_presence(
    store: &mut Store,
    deferred: &mut HashMap<String, VecDeque<Update>>,
    delivered: &mut HashMap<String, Gap>,
    device: &str,
    update: Update,
) {
    let queue = deferred.entry(device.to_owned()).or_default();
    if matches!(update, Update::Seen(_)) && matches!(queue.back(), Some(Update::Seen(_))) {
        queue.pop_back();
    }
    queue.push_back(update);
    // Keep a failed connection ahead of later updates. Advancing last seen before
    // this write succeeds could erase the boundary needed to create its gap.
    while let Some(update) = queue.front() {
        if matches!(update, Update::Connect { .. }) {
            retry_clear(store, delivered, device);
        }
        let result = retry_busy(|| match update {
            Update::Connect {
                stamp,
                min_gap_ms,
                elapsed_qualifies,
                ..
            } => store.begin_device_connection(device, *stamp, *min_gap_ms, *elapsed_qualifies),
            Update::Seen(stamp) => store.record_device_connection(device, *stamp),
        });
        if let Err(error) = result {
            tracing::warn!(%device, %error, "could not update phone presence");
            if is_busy(&error) {
                return;
            }
        }
        if let Some(Update::Connect { reply, .. }) = queue.pop_front() {
            reply_gap(store, delivered, device, reply);
        }
    }
    deferred.remove(device);
}

fn is_busy(error: &anyhow::Error) -> bool {
    error
        .downcast_ref::<rusqlite::Error>()
        .is_some_and(|error| {
            error.sqlite_error_code().is_some_and(|code| {
                matches!(code, ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
            })
        })
}

fn retry_busy<T>(mut write: impl FnMut() -> anyhow::Result<T>) -> anyhow::Result<T> {
    match write() {
        Err(error) if is_busy(&error) => write(),
        result => result,
    }
}

fn retry_clear(store: &Store, delivered: &mut HashMap<String, Gap>, device: &str) {
    if let Some(&gap) = delivered.get(device)
        && retry_busy(|| store.finish_device_gap(device, gap)).is_ok()
    {
        delivered.remove(device);
    }
}

fn reply_gap(
    store: &Store,
    delivered: &HashMap<String, Gap>,
    device: &str,
    reply: oneshot::Sender<Option<Gap>>,
) {
    match store.pending_device_gap(device) {
        Ok(gap) => {
            let _ = reply.send(gap.filter(|gap| delivered.get(device) != Some(gap)));
        }
        Err(error) => tracing::warn!(%device, %error, "could not read pending phone gap"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Daemon;

    #[tokio::test]
    async fn clock_jumps_do_not_qualify_short_gaps_or_poison_later_presence() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("store.sqlite");
        let mut store = Store::open(&db).unwrap();
        store.insert_device("phone", "Phone", &[0], 1).unwrap();
        let daemon = Daemon::open(store, vec![]).unwrap();
        let presence = &daemon.phone_presence;
        let tick = Instant::now();
        let minimum = Duration::from_secs(2);
        let connect = |wall, elapsed| {
            presence.connected_at(
                "phone",
                wall,
                tick + Duration::from_millis(elapsed),
                minimum,
            )
        };
        let disconnect = |wall, elapsed| {
            presence.disconnected_at("phone", wall, tick + Duration::from_millis(elapsed));
        };

        assert_eq!(connect(1_000, 0).await.unwrap(), None);
        disconnect(1_100, 100);
        assert_eq!(connect(91_100, 200).await.unwrap(), None);
        disconnect(91_200, 300);
        let gap = connect(1_500, 2_500).await.unwrap().unwrap();
        assert_eq!(gap.start.at_ms, 91_200);
        assert_eq!(gap.end.at_ms, 1_500);
        let gate = presence.delivery_gate("phone").unwrap().lock_owned().await;
        presence.finish("phone", gap, gate);
        assert_eq!(presence.pending_gap("phone").await, None);
        disconnect(1_600, 2_600);
        let gap = connect(4_000, 5_000).await.unwrap().unwrap();
        assert_eq!(gap.start.at_ms, 1_600);
        assert_eq!(gap.end.at_ms, 4_000);
    }

    #[tokio::test]
    async fn failed_clear_hides_the_delivered_gap_until_sqlite_can_clear_it() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("store.sqlite");
        let mut store = Store::open(&db).unwrap();
        store.insert_device("phone", "Phone", &[0], 1).unwrap();
        let daemon = Daemon::open(store, vec![]).unwrap();
        let presence = &daemon.phone_presence;
        assert_eq!(
            presence
                .connected("phone", 1, Duration::ZERO)
                .await
                .unwrap(),
            None
        );
        presence.disconnected("phone");
        let gap = presence
            .connected("phone", now_ms(), Duration::ZERO)
            .await
            .unwrap()
            .unwrap();

        let writer = rusqlite::Connection::open(&db).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let gate = presence.delivery_gate("phone").unwrap().lock_owned().await;
        presence.finish("phone", gap, gate);
        assert_eq!(presence.pending_gap("phone").await, None);
        let reader = Store::open_reader(&db).unwrap();
        assert_eq!(reader.pending_device_gap("phone").unwrap(), Some(gap));
        writer.execute_batch("ROLLBACK").unwrap();
        assert_eq!(presence.pending_gap("phone").await, None);
        assert_eq!(reader.pending_device_gap("phone").unwrap(), None);
    }
}
