use crate::store::Store;
use crate::store::catch_up::{Gap, PendingGap, PresenceStamp};
use rusqlite::ErrorCode;
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};
use styr_core::event::{TimestampMs, now_ms};
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, oneshot};

const REPLY_TIMEOUT: Duration = Duration::from_millis(250);

#[derive(Default)]
struct LivePhone {
    sockets: usize,
    /// Sockets of an app that says when it displays a request (`request_shown`).
    reporting: usize,
    disconnected: Option<Instant>,
    catch_up: Arc<AsyncMutex<()>>,
}

#[derive(Default)]
struct Live {
    phones: HashMap<String, LivePhone>,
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
    Pending(oneshot::Sender<Vec<PendingGap>>),
    Finish {
        through: i64,
        // A second socket may read the pending gap as soon as this lease drops.
        _lease: OwnedMutexGuard<()>,
    },
}

/// Capture the published event cursor when ordering each socket transition.
/// SQLite runs on the presence worker.
pub(crate) struct PhonePresence {
    live: Mutex<Live>,
    cursor: Arc<AtomicI64>,
    jobs: Option<mpsc::Sender<(String, Action)>>,
}

impl PhonePresence {
    fn stamp(&self, at_ms: TimestampMs) -> PresenceStamp {
        PresenceStamp {
            at_ms,
            cursor: Some(self.cursor.load(Ordering::Acquire)),
        }
    }

    pub(super) fn new(db: Option<PathBuf>, cursor: Arc<AtomicI64>) -> Self {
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
            cursor,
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
        let stamp = self.stamp(at);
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
                self.enqueue(device, Action::Presence(Update::Seen(self.stamp(at))));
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
            self.enqueue(device, Action::Presence(Update::Seen(self.stamp(now_ms()))));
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

    /// This connected socket's app reports the requests it displays.
    pub(crate) fn reports_shown(&self, device: &str, on: bool) {
        let mut live = self.live.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(phone) = live.phones.get_mut(device) {
            if on {
                phone.reporting += 1;
            } else {
                phone.reporting = phone.reporting.saturating_sub(1);
            }
        }
    }

    /// The connected phones, each with whether its app reports what it displays,
    /// as of one moment.
    pub(super) fn live_phones(&self) -> HashMap<String, bool> {
        self.live
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .phones
            .iter()
            .filter(|(_, phone)| phone.sockets > 0)
            .map(|(device, phone)| (device.clone(), phone.reporting > 0))
            .collect()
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

    pub(super) async fn pending_gaps(&self, device: &str) -> Vec<PendingGap> {
        let (reply, receive) = oneshot::channel();
        self.enqueue(device, Action::Pending(reply));
        receive.await.unwrap_or_default()
    }

    pub(super) fn finish(&self, device: &str, through: i64, lease: OwnedMutexGuard<()>) {
        self.enqueue(
            device,
            Action::Finish {
                through,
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
    let mut delivered = HashMap::new();
    let mut deferred: HashMap<String, VecDeque<Update>> = HashMap::new();
    let mut stuck: HashMap<String, u32> = HashMap::new();
    let retry_delay = Duration::from_millis(500);
    let mut retry_at = Instant::now() + retry_delay;
    loop {
        if !deferred.is_empty() && Instant::now() >= retry_at {
            deferred.retain(|device, queue| {
                let result = flush_presence(&mut store, &mut delivered, device, queue);
                settle_presence(device, result, &mut stuck, queue.is_empty());
                !queue.is_empty()
            });
            retry_at = Instant::now() + retry_delay;
        }
        let next = if deferred.is_empty() {
            jobs.recv()
                .map_err(|_| mpsc::RecvTimeoutError::Disconnected)
        } else {
            jobs.recv_timeout(retry_at.saturating_duration_since(Instant::now()))
        };
        let (device, action) = match next {
            Ok(job) => job,
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(mpsc::RecvTimeoutError::Disconnected) => return,
        };
        match action {
            Action::Presence(update) => {
                let queue = deferred.entry(device.clone()).or_default();
                if matches!(update, Update::Seen(_))
                    && matches!(queue.back(), Some(Update::Seen(_)))
                {
                    queue.pop_back();
                }
                queue.push_back(update);
                let result = flush_presence(&mut store, &mut delivered, &device, queue);
                settle_presence(&device, result, &mut stuck, queue.is_empty());
                if queue.is_empty() {
                    deferred.remove(&device);
                }
            }
            Action::Pending(reply) => {
                let _ = reply.send(read_gaps(&store, &mut delivered, &device));
            }
            Action::Finish { through, _lease } => {
                if let Err(error) = retry_busy(|| store.finish_device_gaps(&device, through)) {
                    delivered.insert(device.clone(), through);
                    tracing::warn!(%device, %error, "could not clear delivered phone gap");
                }
            }
        }
    }
}

/// Consecutive failed flushes (about ten seconds of deferred retries) before one warning.
const STUCK_REPORT_AFTER: u32 = 20;

fn flush_presence(
    store: &mut Store,
    delivered: &mut HashMap<String, i64>,
    device: &str,
    queue: &mut VecDeque<Update>,
) -> anyhow::Result<()> {
    // A failed transition stays ahead of observations that could obscure its gap.
    while let Some(update) = queue.front() {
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
            if matches!(store.device(device), Ok(None)) {
                queue.clear();
            }
            return Err(error);
        }
        if let Some(Update::Connect { reply, .. }) = queue.pop_front() {
            let _ = reply.send(
                read_gaps(store, delivered, device)
                    .first()
                    .map(|pending| pending.gap),
            );
        }
    }
    Ok(())
}

/// Retries are silent. A write that stays blocked or failing is reported once, when it
/// has failed for a long stretch; the queued transitions are kept and written later.
fn settle_presence(
    device: &str,
    result: anyhow::Result<()>,
    stuck: &mut HashMap<String, u32>,
    drained: bool,
) {
    match result {
        Ok(()) => {
            stuck.remove(device);
        }
        Err(error) => {
            let attempts = stuck.entry(device.to_owned()).or_default();
            *attempts += 1;
            if *attempts == STUCK_REPORT_AFTER {
                tracing::warn!(%device, %error, "could not update phone presence");
            }
        }
    }
    if drained {
        stuck.remove(device);
    }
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

fn read_gaps(store: &Store, delivered: &mut HashMap<String, i64>, device: &str) -> Vec<PendingGap> {
    let mut after = delivered.get(device).copied().unwrap_or_default();
    if after != 0 && retry_busy(|| store.finish_device_gaps(device, after)).is_ok() {
        delivered.remove(device);
        after = 0;
    }
    match store.pending_device_gaps(device, after) {
        Ok(gaps) => gaps,
        Err(error) => {
            tracing::warn!(%device, %error, "could not read pending phone gaps");
            Vec::new()
        }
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
        let through = presence.pending_gaps("phone").await.last().unwrap().id;
        presence.finish("phone", through, gate);
        assert!(presence.pending_gaps("phone").await.is_empty());
        disconnect(1_600, 2_600);
        let gap = connect(4_000, 5_000).await.unwrap().unwrap();
        assert_eq!(gap.start.at_ms, 1_600);
        assert_eq!(gap.end.at_ms, 4_000);
    }

    #[tokio::test]
    async fn a_failed_connect_is_retried_before_later_presence_updates() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("store.sqlite");
        let mut store = Store::open(&db).unwrap();
        store.insert_device("phone", "Phone", &[0], 1).unwrap();
        let daemon = Daemon::open(store, vec![]).unwrap();
        let presence = &daemon.phone_presence;
        let minimum = Duration::from_secs(2);
        let tick = Instant::now();
        assert_eq!(
            presence
                .connected_at("phone", 1_000, tick, minimum)
                .await
                .unwrap(),
            None
        );
        presence.disconnected_at("phone", 1_100, tick + Duration::from_millis(100));
        assert!(presence.pending_gaps("phone").await.is_empty());

        let writer = rusqlite::Connection::open(&db).unwrap();
        writer
            .execute_batch(
                "CREATE TRIGGER fail_gap BEFORE INSERT ON phone_presence_gaps
                 BEGIN SELECT RAISE(FAIL, 'temporary write failure'); END;",
            )
            .unwrap();
        let mut reply =
            presence.connected_at("phone", 4_000, tick + Duration::from_secs(3), minimum);
        assert!(PhonePresence::gap_from(&mut reply).await.is_err());
        presence.seen("phone");
        writer.execute_batch("DROP TRIGGER fail_gap").unwrap();

        let gap = tokio::time::timeout(Duration::from_secs(3), reply)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(gap.start.at_ms, 1_100);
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

        let through = presence.pending_gaps("phone").await.last().unwrap().id;
        let writer = rusqlite::Connection::open(&db).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let gate = presence.delivery_gate("phone").unwrap().lock_owned().await;
        presence.finish("phone", through, gate);
        assert!(presence.pending_gaps("phone").await.is_empty());
        let reader = Store::open_reader(&db).unwrap();
        assert_eq!(reader.pending_device_gaps("phone", 0).unwrap()[0].gap, gap);
        writer.execute_batch("ROLLBACK").unwrap();
        assert!(presence.pending_gaps("phone").await.is_empty());
        assert!(reader.pending_device_gaps("phone", 0).unwrap().is_empty());
    }

    #[derive(Clone, Default)]
    struct CapturedLogs(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for CapturedLogs {
        fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for CapturedLogs {
        type Writer = CapturedLogs;

        fn make_writer(&'a self) -> Self::Writer {
            self.clone()
        }
    }

    fn captured_logs() -> CapturedLogs {
        static LOGS: std::sync::OnceLock<CapturedLogs> = std::sync::OnceLock::new();
        LOGS.get_or_init(|| {
            let logs = CapturedLogs::default();
            let subscriber = tracing_subscriber::fmt()
                .with_writer(logs.clone())
                .with_ansi(false)
                .with_max_level(tracing::Level::WARN)
                .finish();
            let _ = tracing::subscriber::set_global_default(subscriber);
            logs
        })
        .clone()
    }

    #[tokio::test]
    async fn a_write_blocked_by_a_short_lock_is_kept_and_logs_nothing() {
        let logs = captured_logs();
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("store.sqlite");
        let mut store = Store::open(&db).unwrap();
        store.insert_device("lock-phone", "Phone", &[0], 1).unwrap();
        let daemon = Daemon::open(store, vec![]).unwrap();
        let presence = &daemon.phone_presence;
        let minimum = Duration::from_secs(2);
        let tick = Instant::now();
        assert_eq!(
            presence
                .connected_at("lock-phone", 1_000, tick, minimum)
                .await
                .unwrap(),
            None
        );
        presence.disconnected_at("lock-phone", 1_100, tick + Duration::from_millis(100));
        assert!(presence.pending_gaps("lock-phone").await.is_empty());

        // Another writer holds the database for about a second while the reconnect is written.
        let writer = rusqlite::Connection::open(&db).unwrap();
        writer.execute_batch("BEGIN IMMEDIATE").unwrap();
        let mut reply =
            presence.connected_at("lock-phone", 4_000, tick + Duration::from_secs(3), minimum);
        let release = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(1));
            writer.execute_batch("COMMIT").unwrap();
        });
        let gap = tokio::time::timeout(Duration::from_secs(10), &mut reply)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        release.join().unwrap();
        assert_eq!(gap.start.at_ms, 1_100);
        assert_eq!(gap.end.at_ms, 4_000);

        // Prove the capture works, so the silence below means something.
        tracing::warn!(device = "lock-phone", "capture check");
        let captured = String::from_utf8(logs.0.lock().unwrap().clone()).unwrap();
        assert!(captured.contains("capture check"), "{captured}");
        assert!(
            !captured
                .lines()
                .any(|line| line.contains("could not update phone presence")
                    && line.contains("lock-phone")),
            "{captured}"
        );
    }
}
