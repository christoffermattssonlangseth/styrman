//! Passive self-monitoring. Never changes a limit or takes corrective action.
use super::Daemon;
use crate::push::{Notification, SendResult};
use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use styr_core::event::now_ms;
use styr_core::ipc::{DaemonHealth, HealthLevel, HealthMetric};
use tokio::sync::watch;

#[path = "health_process.rs"]
mod process;

pub(super) const BUS_CAPACITY: usize = 1024;
const INTERVAL: Duration = Duration::from_secs(30);
const PUSH_INTERVAL_MS: i64 = 3_600_000;
// Six consecutive samples span 150 seconds, longer than the 120 second
// phone write timeout. One stalled receiver can fill the entire ring.
const BUS_OVER_SAMPLES: usize = 6;
const FAILURE_WINDOW: Duration = Duration::from_secs(600);

#[derive(Default)]
pub(crate) struct Monitor {
    db: Option<PathBuf>,
    latest: Mutex<Option<DaemonHealth>>,
    pub(crate) banner: watch::Sender<Vec<String>>,
    pub(crate) websockets: Gauge,
    pub(crate) replies: Gauge,
    pub(crate) failures: Arc<Failures>,
    high_bus_samples: AtomicUsize,
    pushes: Mutex<BTreeMap<String, PushState>>,
}

enum PushState {
    Sending,
    Sent(i64),
}

// A dropped socket, cancelled send, or discarded queue also releases its count.
#[derive(Clone, Default)]
pub(crate) struct Gauge(Arc<AtomicUsize>);
pub(crate) struct Counted(Arc<AtomicUsize>);

impl Gauge {
    pub(crate) fn enter(&self) -> Counted {
        self.0.fetch_add(1, Ordering::Relaxed);
        Counted(self.0.clone())
    }

    fn value(&self) -> u64 {
        self.0.load(Ordering::Relaxed) as u64
    }
}

impl Drop for Counted {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// At most one bucket per second, even when the provider is down.
#[derive(Default)]
pub(crate) struct Failures(Mutex<VecDeque<(Instant, u64)>>);

impl Failures {
    pub(crate) fn record(&self, result: &SendResult) {
        if matches!(result, SendResult::Failed(_)) {
            self.update(Instant::now(), true);
        }
    }

    fn update(&self, now: Instant, failed: bool) -> u64 {
        let mut buckets = self.0.lock().unwrap_or_else(|p| p.into_inner());
        while buckets
            .front()
            .is_some_and(|(at, _)| now.duration_since(*at) >= FAILURE_WINDOW)
        {
            buckets.pop_front();
        }
        if failed {
            if let Some((at, n)) = buckets.back_mut()
                && now.duration_since(*at) < Duration::from_secs(1)
            {
                *n += 1;
            } else {
                buckets.push_back((now, 1));
            }
        }
        buckets.iter().map(|(_, n)| n).sum()
    }
}

fn level(value: u64, limit: Option<u64>) -> HealthLevel {
    let Some(limit) = limit else {
        return HealthLevel::Ok;
    };
    let used = u128::from(value) * 100;
    if used >= u128::from(limit) * 90 {
        HealthLevel::Over
    } else if used >= u128::from(limit) * 70 {
        HealthLevel::Near
    } else {
        HealthLevel::Ok
    }
}

fn reading(
    label: &str,
    value: Result<u64, String>,
    limit: Option<u64>,
    error: Option<String>,
    ceiling: HealthLevel,
) -> HealthMetric {
    let (value, error) = match value {
        Ok(v) => (Some(v), error),
        Err(e) => (None, Some(e)),
    };
    let level = match (value, &error) {
        (Some(v), None) => level(v, limit).min(ceiling),
        _ => HealthLevel::Over,
    };
    let mut message = format!("styrd · {label}");
    if let Some(v) = value {
        message.push_str(&format!(" {v}"));
        if let Some(l) = limit {
            message.push_str(&format!("/{l}"));
            if l > 0 {
                message.push_str(&format!(" ({}%)", u128::from(v) * 100 / u128::from(l)));
            }
        }
    }
    if let Some(e) = &error {
        message.push_str(&format!(" ({e})"));
    } else {
        message.push_str(match level {
            HealthLevel::Ok => " · OK",
            HealthLevel::Near => " · near limit",
            HealthLevel::Over => " · critical",
        });
    }
    HealthMetric {
        level,
        value,
        limit,
        error,
        message,
    }
}

fn size(path: &Path, wal: bool) -> Result<u64, String> {
    match std::fs::metadata(path) {
        Ok(m) => Ok(m.len()),
        Err(e) if wal && e.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(e) => Err(e.to_string()),
    }
}

impl Monitor {
    pub(super) fn new(db: Option<PathBuf>) -> Self {
        Self {
            db,
            ..Self::default()
        }
    }

    pub(super) fn latest(&self) -> Option<DaemonHealth> {
        self.latest
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone()
    }

    pub(super) fn warnings(&self) -> Vec<String> {
        self.latest()
            .into_iter()
            .flat_map(|s| s.metrics.into_values())
            .filter(|m| m.level != HealthLevel::Ok)
            .map(|m| m.message)
            .collect()
    }

    fn bus_reading(&self, depth: usize) -> HealthMetric {
        let limit = Some(BUS_CAPACITY as u64);
        let streak = if level(depth as u64, limit) == HealthLevel::Over {
            self.high_bus_samples.fetch_add(1, Ordering::Relaxed) + 1
        } else {
            self.high_bus_samples.store(0, Ordering::Relaxed);
            0
        };
        let ceiling = if streak >= BUS_OVER_SAMPLES {
            HealthLevel::Over
        } else {
            HealthLevel::Near
        };
        reading("event bus", Ok(depth as u64), limit, None, ceiling)
    }

    fn collect(
        &self,
        bus: usize,
        files: std::io::Result<u64>,
        limit: std::io::Result<Option<u64>>,
    ) -> DaemonHealth {
        let mut metrics = BTreeMap::new();
        metrics.insert("event_bus_depth".to_owned(), self.bus_reading(bus));
        let mut add = |name: &str, label, value, limit, error| {
            metrics.insert(
                name.to_owned(),
                reading(label, value, limit, error, HealthLevel::Over),
            );
        };
        let (limit, err) = match limit {
            Ok(l) => (l, None),
            Err(e) => (None, Some(format!("getrlimit: {e}"))),
        };
        add(
            "open_files",
            "open files",
            files.map_err(|e| e.to_string()),
            limit,
            err,
        );
        let task = process::threads_and_rss().map_err(|e| e.to_string());
        add("threads", "threads", task.clone().map(|t| t.0), None, None);
        add(
            "resident_bytes",
            "resident bytes",
            task.map(|t| t.1),
            None,
            None,
        );
        let (db, wal) = if let Some(path) = &self.db {
            let mut wal = path.as_os_str().to_owned();
            wal.push("-wal");
            (size(path, false), size(Path::new(&wal), true))
        } else {
            (Ok(0), Ok(0)) // In-memory test database.
        };
        add("db_bytes", "SQLite bytes", db, None, None);
        add("wal_bytes", "SQLite WAL bytes", wal, None, None);
        add(
            "phone_send_queue_depth",
            "phone replies and writes pending",
            Ok(self.replies.value()),
            None,
            None,
        );
        add(
            "websockets",
            "WebSockets",
            Ok(self.websockets.value()),
            None,
            None,
        );
        let failures = self.failures.update(Instant::now(), false);
        add(
            "push_failures_10m",
            "push failures in 10 min",
            Ok(failures),
            None,
            (failures >= 2).then(|| "repeated delivery failures".into()),
        );
        let level = metrics
            .values()
            .map(|m| m.level)
            .max()
            .unwrap_or(HealthLevel::Ok);
        DaemonHealth {
            sampled_ms: now_ms(),
            level,
            metrics,
        }
    }

    fn publish(&self, sample: DaemonHealth) -> Vec<(String, String)> {
        let mut latest = self.latest.lock().unwrap_or_else(|p| p.into_inner());
        let mut over = Vec::new();
        for (cause, metric) in &sample.metrics {
            let previous = latest.as_ref().and_then(|s| s.metrics.get(cause));
            if metric.level != HealthLevel::Ok
                && previous.is_none_or(|m| m.level == HealthLevel::Ok)
            {
                tracing::warn!(%cause, "{}", metric.message);
            }
            if metric.level == HealthLevel::Over {
                over.push((cause.clone(), metric.message.clone()));
            }
        }
        *latest = Some(sample);
        drop(latest);
        let warnings: Vec<_> = over.iter().map(|(_, message)| message.clone()).collect();
        self.banner.send_if_modified(|old| {
            if *old == warnings {
                return false;
            }
            *old = warnings;
            true
        });
        over
    }
}

impl Daemon {
    fn sample_health(
        self: &Arc<Self>,
        files: std::io::Result<u64>,
        limit: std::io::Result<Option<u64>>,
    ) {
        let sample = self.health.collect(self.bus.len(), files, limit);
        let now = sample.sampled_ms;
        let over = self.health.publish(sample);
        if over.is_empty() {
            return;
        }
        let Some(pusher) = self.pusher() else { return };
        // A missing token must not consume the first hour of alerts when a
        // phone registers during an incident. Delivery rechecks permissions.
        let eligible = self.lock_store_devices().is_ok_and(|devices| {
            devices.iter().any(|d| {
                !d.revoked
                    && d.notify
                    && d.push_token.is_some()
                    && pusher.supports_platform(d.push_platform)
                    && self.check(&d.id, crate::api::Need::Manage, None).is_ok()
            })
        });
        if !eligible {
            return;
        }
        for (cause, body) in over {
            // Keep a slow delivery from overlapping the next sample.
            if !self.reserve_health_push(&cause, now) {
                continue;
            }
            let daemon = self.clone();
            tokio::spawn(async move {
                let note = Notification {
                    title: format!("Styrman on {}", Daemon::host_name()),
                    body,
                    category: Some("DAEMON_HEALTH"),
                    collapse_id: Some(format!("styrd-{cause}")),
                    session: None,
                    request: None,
                };
                let results = daemon
                    .push_to_devices_filtered(&note, None, true, |_| true)
                    .await;
                let sent = results
                    .iter()
                    .any(|(_, result)| *result == SendResult::Sent);
                daemon.finish_health_push(&cause, sent);
            });
        }
    }

    fn reserve_health_push(&self, cause: &str, now: i64) -> bool {
        let mut pushes = self.health.pushes.lock().unwrap_or_else(|p| p.into_inner());
        match pushes.get(cause) {
            Some(PushState::Sending) => return false,
            Some(PushState::Sent(last)) if !due(Some(*last), now) => return false,
            None => {
                let key = format!("daemon_health_push:{cause}");
                if let Some(last) = self
                    .lock()
                    .store
                    .meta(&key)
                    .ok()
                    .flatten()
                    .and_then(|s| s.parse().ok())
                    && !due(Some(last), now)
                {
                    pushes.insert(cause.to_owned(), PushState::Sent(last));
                    return false;
                }
            }
            _ => {}
        }
        pushes.insert(cause.to_owned(), PushState::Sending);
        true
    }

    fn finish_health_push(&self, cause: &str, sent: bool) {
        let mut pushes = self.health.pushes.lock().unwrap_or_else(|p| p.into_inner());
        if !sent {
            // No owner received it. Retry on the next sample if still critical.
            pushes.remove(cause);
            return;
        }
        let now = now_ms();
        pushes.insert(cause.to_owned(), PushState::Sent(now));
        let key = format!("daemon_health_push:{cause}");
        if let Err(error) = self.lock().store.set_meta(&key, &now.to_string()) {
            tracing::warn!(%error, "could not save daemon health push time");
        }
    }

    /// Drive the same sampler without changing RLIMIT_NOFILE for the test runner.
    #[cfg(feature = "testkit")]
    pub fn test_sample_health(self: &Arc<Self>, files: u64, limit: u64) {
        self.sample_health(Ok(files), Ok(Some(limit)));
    }
}

fn due(last: Option<i64>, now: i64) -> bool {
    last.is_none_or(|t| now.saturating_sub(t) >= PUSH_INTERVAL_MS)
}

pub(crate) fn start(
    daemon: Arc<Daemon>,
    mut stop: watch::Receiver<bool>,
) -> tokio::task::JoinHandle<()> {
    // Make the first sample available before serving IPC or the phone API.
    daemon.sample_health(process::open_files(), process::nofile());
    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = stop.changed() => break,
                _ = tokio::time::sleep(INTERVAL) => {
                    daemon.sample_health(process::open_files(), process::nofile());
                }
            }
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use HealthLevel::*;

    #[test]
    fn thresholds_do_not_round_up_or_overflow() {
        for (used, expected) in [
            (179, Ok),
            (180, Near),
            (230, Near),
            (231, Over),
            (256, Over),
        ] {
            assert_eq!(level(used, Some(256)), expected);
        }
        assert_eq!(level(7, Some(10)), Near);
        assert_eq!(level(9, Some(10)), Over);
        assert_eq!(level(u64::MAX, Some(u64::MAX)), Over);
        assert_eq!(level(u64::MAX, None), Ok);
    }

    #[test]
    fn rate_limit_includes_a_recovery_and_expires_at_one_hour() {
        assert!(due(None, 0));
        assert!(!due(Some(0), PUSH_INTERVAL_MS - 1));
        assert!(due(Some(0), PUSH_INTERVAL_MS));
    }

    #[test]
    fn failures_age_out_even_if_there_are_no_more_sends() {
        let failures = Failures::default();
        failures.record(&SendResult::Sent);
        let start = Instant::now();
        assert_eq!(failures.update(start, false), 0);
        failures.update(start, true);
        failures.update(start, true);
        let later = start + Duration::from_secs(30);
        assert_eq!(failures.update(later, true), 3);
        assert_eq!(failures.update(start + FAILURE_WINDOW, false), 1);
        assert_eq!(failures.update(later + FAILURE_WINDOW, false), 0);
    }

    #[test]
    fn only_over_updates_the_banner_and_recovery_clears_it() {
        let monitor = Monitor::default();
        let mut banner = monitor.banner.subscribe();
        let publish =
            |files| monitor.publish(monitor.collect(0, Result::Ok(files), Result::Ok(Some(10))));
        publish(7);
        assert_eq!(monitor.warnings().len(), 1);
        assert!(!banner.has_changed().unwrap());
        publish(9);
        assert_eq!(banner.borrow_and_update().len(), 1);
        publish(9);
        assert!(!banner.has_changed().unwrap());
        publish(8);
        assert!(banner.has_changed().unwrap());
        assert!(banner.borrow_and_update().is_empty());
        publish(6);
        assert!(monitor.warnings().is_empty());
    }

    #[test]
    fn a_full_bus_must_outlast_a_stalled_socket_before_alerting() {
        let monitor = Monitor::default();
        let sample =
            |bus| monitor.publish(monitor.collect(bus, Result::Ok(1), Result::Ok(Some(10))));
        for _ in 0..5 {
            assert!(sample(BUS_CAPACITY).is_empty());
        }
        assert_eq!(monitor.latest().unwrap().level, Near);
        assert!(sample(921).is_empty()); // Below 90% resets the streak.
        for _ in 0..5 {
            assert!(sample(922).is_empty());
        }
        assert_eq!(sample(922)[0].0, "event_bus_depth");
        assert_eq!(monitor.latest().unwrap().level, Over);
        assert!(sample(0).is_empty());
        assert!(monitor.banner.borrow().is_empty());
    }

    #[test]
    fn errors_and_queue_pressure_are_independent() {
        let monitor = Monitor::default();
        let reply = monitor.replies.enter();
        monitor
            .failures
            .record(&SendResult::BadToken("expired".into()));
        let snapshot = monitor.collect(
            0,
            Err(std::io::ErrorKind::PermissionDenied.into()),
            Result::Ok(Some(10)),
        );
        assert_eq!(snapshot.metrics["open_files"].level, Over);
        assert_eq!(snapshot.metrics["open_files"].value, None);
        assert_eq!(snapshot.metrics["phone_send_queue_depth"].value, Some(1));
        assert_eq!(snapshot.metrics["event_bus_depth"].level, Ok);
        assert_eq!(snapshot.metrics["push_failures_10m"].level, Ok);
        assert_eq!(snapshot.metrics["push_failures_10m"].value, Some(0));
        drop(reply);
        let snapshot = monitor.collect(800, Result::Ok(1), Result::Ok(Some(10)));
        assert_eq!(snapshot.metrics["phone_send_queue_depth"].value, Some(0));
        assert_eq!(snapshot.metrics["event_bus_depth"].level, Near);
        assert_eq!(snapshot.metrics["open_files"].level, Ok);
    }
}
