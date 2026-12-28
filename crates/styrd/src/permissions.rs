//! Permission broker: a blocking hook waits here for the phone.
//!
//! Exactly one `PermissionResolved` is recorded per request, whichever way it ends:
//! - the phone answers → `Selected { … }` by `Phone(device)`;
//! - nobody answers in time → `TimedOut` by `Daemon` (the agent falls back to its
//!   own prompt in the terminal);
//! - the hook process goes away (agent killed it, the user answered in the terminal,
//!   the session ended) → `Cancelled` by `Terminal`, recorded when the wait is dropped.
//! On restart, the daemon cancels requests left open by the previous process.

use crate::daemon::Daemon;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use styr_core::audit::AuditEntry;
use styr_core::event::{
    OptionKind, PermissionDecision, PermissionOption, PermissionOutcome, Resolver,
};
use styr_core::ids::{DeviceId, RequestId, SessionId};
use tokio::sync::oneshot;

/// How long an answer handler waits for the hook to persist its outcome.
pub(crate) const COMMIT_RECEIPT_TIMEOUT: Duration = Duration::from_millis(500);

struct Answer {
    option: String,
    kind: OptionKind,
    by: AnswerBy,
    audit: Option<AuditEntry>,
    committed: oneshot::Sender<CommitReceipt>,
}

enum AnswerBy {
    Phone(DeviceId),
    Automatic(DeviceId, PermissionDecision),
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum CommitReceipt {
    Committed,
    Closed,
    WriteFailed,
}

struct Pending {
    options: Vec<PermissionOption>,
    tx: oneshot::Sender<Answer>,
}

type PendingRequests = HashMap<(SessionId, RequestId), Pending>;

#[derive(Default)]
pub struct Broker {
    pending: Mutex<PendingRequests>,
    stopping: AtomicBool,
}

#[derive(Debug, thiserror::Error, PartialEq)]
pub enum ResolveError {
    #[error("that request is no longer waiting for an answer")]
    NotPending,
    #[error("'{0}' is not an option of that request")]
    BadOption(String),
}

impl Broker {
    pub(crate) fn stop(&self) {
        self.stopping.store(true, Ordering::Release);
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, PendingRequests> {
        self.pending.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn resolve(
        &self,
        session: &SessionId,
        request: &RequestId,
        option: &str,
        device: DeviceId,
    ) -> Result<(), ResolveError> {
        self.resolve_with_receipt(session, request, option, device, None)
            .map(drop)
    }

    /// Offer a phone answer and return a receipt for its durable resolution.
    pub(crate) fn resolve_with_receipt(
        &self,
        session: &SessionId,
        request: &RequestId,
        option: &str,
        device: DeviceId,
        audit: Option<AuditEntry>,
    ) -> Result<oneshot::Receiver<CommitReceipt>, ResolveError> {
        self.resolve_option(
            session,
            request,
            option,
            AnswerBy::Phone(device),
            None,
            audit,
        )
    }

    pub(crate) fn resolve_automatic(
        &self,
        session: &SessionId,
        request: &RequestId,
        option: &str,
        device: DeviceId,
        decided_by: PermissionDecision,
    ) -> Result<(), ResolveError> {
        self.resolve_option(
            session,
            request,
            option,
            AnswerBy::Automatic(device, decided_by),
            None,
            None,
        )
        .map(drop)
    }

    /// Slack may only select a one-time option, checked against the live waiter.
    pub(crate) fn resolve_once(
        &self,
        session: &SessionId,
        request: &RequestId,
        option: &PermissionOption,
        device: DeviceId,
        audit: AuditEntry,
    ) -> Result<oneshot::Receiver<CommitReceipt>, ResolveError> {
        if !matches!(option.kind, OptionKind::AllowOnce | OptionKind::RejectOnce) {
            return Err(ResolveError::BadOption(option.id.clone()));
        }
        self.resolve_option(
            session,
            request,
            &option.id,
            AnswerBy::Phone(device),
            Some(option.kind),
            Some(audit),
        )
    }

    fn resolve_option(
        &self,
        session: &SessionId,
        request: &RequestId,
        option: &str,
        by: AnswerBy,
        expected_kind: Option<OptionKind>,
        audit: Option<AuditEntry>,
    ) -> Result<oneshot::Receiver<CommitReceipt>, ResolveError> {
        let mut map = self.lock();
        if crate::terminals::is_fallback_key(option) {
            return Err(ResolveError::BadOption(option.to_owned()));
        }
        let key = (session.clone(), request.clone());
        let p = map.get(&key).ok_or(ResolveError::NotPending)?;
        let kind = p
            .options
            .iter()
            .find(|o| {
                // A question's option counts only with the answers in it.
                if o.id == styr_core::event::ANSWER_OPTION {
                    styr_core::event::answers_of(option).is_some()
                } else {
                    o.id == option
                }
            })
            .filter(|o| expected_kind.is_none_or(|kind| o.kind == kind))
            .map(|o| o.kind)
            .ok_or_else(|| ResolveError::BadOption(option.to_owned()))?;
        let p = map.remove(&key).expect("present");
        let (committed, receipt) = oneshot::channel();
        p.tx.send(Answer {
            option: option.to_owned(),
            kind,
            by,
            audit,
            committed,
        })
        .map_err(|_| ResolveError::NotPending)?;
        Ok(receipt)
    }

    pub(crate) fn close(&self, session: &SessionId, request: &RequestId) {
        self.lock().remove(&(session.clone(), request.clone()));
    }

    pub fn is_pending(&self, session: &SessionId, request: &RequestId) -> bool {
        self.lock()
            .contains_key(&(session.clone(), request.clone()))
    }

    /// Whether a hook is waiting for the phone's answer in `session`.
    pub fn has_pending(&self, session: &SessionId) -> bool {
        self.lock().keys().any(|(s, _)| s == session)
    }
}

/// Completes the waiter even when the hook disconnects before getting an answer.
struct Recorder {
    daemon: Arc<Daemon>,
    session: SessionId,
    request: RequestId,
    done: bool,
}

impl Recorder {
    fn record(
        &mut self,
        outcome: PermissionOutcome,
        by: Resolver,
        mut audit: Option<AuditEntry>,
        decided_by: Option<PermissionDecision>,
    ) -> CommitReceipt {
        if std::mem::replace(&mut self.done, true) {
            return CommitReceipt::Closed;
        }
        if let Some(audit) = &mut audit {
            audit.at_ms = styr_core::event::now_ms();
        }
        let result = self.daemon.persist_hook_resolution(
            &self.session,
            &self.request,
            outcome,
            by,
            audit.as_ref(),
            decided_by,
        );
        self.daemon.broker.close(&self.session, &self.request);
        match result {
            Ok(true) => CommitReceipt::Committed,
            Ok(false) => CommitReceipt::Closed,
            Err(error) => {
                tracing::warn!(%error, "recording permission resolution failed");
                self.recover_failed_write();
                CommitReceipt::WriteFailed
            }
        }
    }

    fn recover_failed_write(&self) {
        let cancel = |daemon: &Daemon, session: &SessionId, request: &RequestId| {
            daemon.persist_hook_resolution(
                session,
                request,
                PermissionOutcome::Cancelled,
                Resolver::Daemon,
                None,
                None,
            )
        };
        if cancel(&self.daemon, &self.session, &self.request).is_ok() {
            return;
        }
        // The hook can fall back to the terminal immediately. Only retry closing
        // its card, since an approval never took effect without a durable write.
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            let daemon = Arc::downgrade(&self.daemon);
            let session = self.session.clone();
            let request = self.request.clone();
            runtime.spawn(async move {
                let mut delay = Duration::from_secs(1);
                loop {
                    tokio::time::sleep(delay).await;
                    let Some(daemon) = daemon.upgrade() else {
                        return;
                    };
                    if daemon.broker.stopping.load(Ordering::Acquire)
                        || cancel(&daemon, &session, &request).is_ok()
                    {
                        return;
                    }
                    delay = (delay * 2).min(Duration::from_secs(30));
                }
            });
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // The hook went away before an answer: the user dealt with it in the terminal.
        if !self.daemon.broker.stopping.load(Ordering::Acquire) {
            self.record(PermissionOutcome::Cancelled, Resolver::Terminal, None, None);
        }
    }
}

impl Daemon {
    /// Register synchronously so the waiter can exist before its event is published.
    /// The future ends on an answer, a timeout, or cancellation by the hook.
    pub fn wait_for_permission(
        self: &Arc<Self>,
        session: SessionId,
        request: RequestId,
        options: Vec<PermissionOption>,
        timeout: Duration,
    ) -> impl Future<Output = PermissionOutcome> + use<> {
        self.register_permission_wait(
            session,
            request,
            options,
            Some(timeout),
            PermissionOutcome::TimedOut,
        )
    }

    pub(super) fn register_permission_wait(
        self: &Arc<Self>,
        session: SessionId,
        request: RequestId,
        options: Vec<PermissionOption>,
        timeout: Option<Duration>,
        on_timeout: PermissionOutcome,
    ) -> impl Future<Output = PermissionOutcome> + use<> {
        let (tx, rx) = oneshot::channel();
        self.broker
            .lock()
            .insert((session.clone(), request.clone()), Pending { options, tx });
        let rec = Recorder {
            daemon: self.clone(),
            session,
            request,
            done: false,
        };
        async move {
            let mut rec = rec;
            let received = match timeout {
                Some(timeout) => tokio::time::timeout(timeout, rx).await.ok(),
                None => Some(rx.await),
            };
            match received {
                Some(Ok(a)) => {
                    let outcome = PermissionOutcome::Selected {
                        option: a.option,
                        kind: a.kind,
                    };
                    let (by, decided_by) = match a.by {
                        AnswerBy::Phone(device) => (Resolver::Phone(device), None),
                        AnswerBy::Automatic(device, explanation) => {
                            (Resolver::Phone(device), Some(explanation))
                        }
                    };
                    let committed = rec.record(outcome.clone(), by, a.audit, decided_by);
                    let _ = a.committed.send(committed);
                    if committed == CommitReceipt::Committed {
                        outcome
                    } else {
                        PermissionOutcome::Cancelled
                    }
                }
                Some(Err(_)) => {
                    rec.record(PermissionOutcome::Cancelled, Resolver::Daemon, None, None);
                    PermissionOutcome::Cancelled
                }
                None => {
                    if rec.record(on_timeout.clone(), Resolver::Daemon, None, None)
                        == CommitReceipt::Committed
                    {
                        on_timeout
                    } else {
                        PermissionOutcome::Cancelled
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{daemon::BusMsg, store::Store};
    use styr_core::event::{EventKind, EventSource, ToolInfo, ToolKind};
    use styr_core::ids::{AgentKind, NativeSessionRef};
    use styr_core::ipc::SessionUpdate;

    fn open_request(
        daemon: &Arc<Daemon>,
    ) -> (
        SessionId,
        RequestId,
        impl Future<Output = PermissionOutcome> + use<>,
    ) {
        let native = NativeSessionRef::new(AgentKind::Claude, "test");
        let session = daemon.set_sharing(&native, true).unwrap();
        let request = RequestId::generate();
        let options = vec![PermissionOption {
            id: "yes".into(),
            kind: OptionKind::AllowOnce,
            label: "Yes".into(),
        }];
        let wait = daemon.wait_for_permission(
            session.clone(),
            request.clone(),
            options.clone(),
            Duration::from_secs(30),
        );
        daemon
            .ingest(
                &SessionUpdate::for_native(native),
                EventSource::Hook,
                vec![EventKind::PermissionRequested {
                    request: request.clone(),
                    call: None,
                    reason: None,
                    options,
                    expires_at_ms: None,
                    tool: ToolInfo {
                        name: "Read".into(),
                        title: "Read".into(),
                        kind: ToolKind::Read,
                        input: serde_json::Value::Null,
                        locations: vec![],
                    },
                    decided_by: None,
                    new_command_tokens: None,
                }],
            )
            .unwrap();
        (session, request, wait)
    }

    #[tokio::test(start_paused = true)]
    async fn review_perms_hook_write_failure_eventually_closes_the_card() {
        use styr_core::team::ClaimKind;
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("store.sqlite");
        let daemon = Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
        let (session, request, wait) = open_request(&daemon);
        let claim_key = session.as_str();
        let store = Store::open(&db).unwrap();
        store
            .upsert_claim(ClaimKind::Session, claim_key, "owner", "Owner", 1, None)
            .unwrap();
        let conn = rusqlite::Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TRIGGER reject_resolution BEFORE INSERT ON events
            WHEN NEW.kind = 'permission_resolved' BEGIN SELECT RAISE(ABORT, 'fixture write failure'); END;").unwrap();
        let mut bus = daemon.subscribe();
        let (answer, outcome) = tokio::join!(
            daemon.answer_permission(&session, &request, "yes", "phone".into()),
            wait,
        );
        assert!(answer.unwrap_err().contains("couldn't save"));
        assert_eq!(outcome, PermissionOutcome::Cancelled);
        assert!(daemon.request_open(&session, &request));
        assert!(
            store
                .get_claim(ClaimKind::Session, claim_key)
                .unwrap()
                .is_some()
        );
        conn.execute_batch("DROP TRIGGER reject_resolution")
            .unwrap();
        let closed = tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                if let BusMsg::Event(event) = bus.recv().await.unwrap()
                    && matches!(&event.kind, EventKind::PermissionResolved { request: id, .. } if id == &request)
                {
                    break event.kind;
                }
            }
        }).await.unwrap();
        assert!(matches!(
            closed,
            EventKind::PermissionResolved {
                outcome: PermissionOutcome::Cancelled,
                by: Resolver::Daemon,
                ..
            }
        ));
        assert!(!daemon.request_open(&session, &request));
        assert!(
            store
                .get_claim(ClaimKind::Session, claim_key)
                .unwrap()
                .is_none()
        );
        assert_eq!(
            daemon
                .events(&session, 0, 100)
                .unwrap()
                .iter()
                .filter(|ev| ev.kind == closed)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn review_perms_dropped_answer_handler_keeps_the_winning_audit() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("store.sqlite");
        let daemon = Daemon::open(Store::open(&db).unwrap(), vec![]).unwrap();
        let (session, request, wait) = open_request(&daemon);
        {
            let audit = AuditEntry::new(styr_core::audit::AuditKind::Approve, "yes")
                .device("phone")
                .person("owner")
                .session(session.to_string());
            let answer = daemon.answer_permission_with_audit(
                &session,
                &request,
                "yes",
                "phone".into(),
                Some(audit),
            );
            tokio::pin!(answer);
            assert!(futures_util::poll!(&mut answer).is_pending());
        }
        assert!(
            matches!(wait.await, PermissionOutcome::Selected { option, .. } if option == "yes")
        );
        let audits = Store::open(&db)
            .unwrap()
            .audit_entries(0, 100, Some("owner"))
            .unwrap();
        assert_eq!(audits.len(), 1);
        assert_eq!(audits[0].device_id.as_deref(), Some("phone"));
    }

    #[tokio::test(start_paused = true)]
    async fn stalled_hook_returns_an_unconfirmed_answer_and_commits_once() {
        let daemon = Daemon::open(Store::open_in_memory().unwrap(), vec![]).unwrap();
        let (session, request, wait) = open_request(&daemon);
        let answer = tokio::time::timeout(
            COMMIT_RECEIPT_TIMEOUT * 2,
            daemon.answer_permission_with_audit(&session, &request, "yes", "phone".into(), None),
        )
        .await
        .unwrap()
        .unwrap();
        assert!(!answer.confirmed);
        assert!(answer.suggestion.is_none());
        assert!(daemon.request_open(&session, &request));
        assert!(
            daemon
                .answer_permission(&session, &request, "yes", "other-phone".into())
                .await
                .is_err()
        );

        assert!(matches!(wait.await, PermissionOutcome::Selected { option, .. } if option == "yes"));
        let events = daemon.events(&session, 0, 100).unwrap();
        let resolutions: Vec<_> = events
            .iter()
            .filter(|ev| matches!(&ev.kind, EventKind::PermissionResolved { request: id, .. } if id == &request))
            .collect();
        assert_eq!(resolutions.len(), 1);
        assert!(matches!(
            &resolutions[0].kind,
            EventKind::PermissionResolved { by: Resolver::Phone(device), .. } if device.as_str() == "phone"
        ));
    }

    /// A question is answered only with what was picked: a bare "answer" (a one-tap
    /// approve) closed Claude's question unanswered.
    #[test]
    fn a_question_needs_its_answers() {
        let b = Broker::default();
        let session = SessionId::from("S");
        let request = RequestId::generate();
        let (tx, _rx) = oneshot::channel();
        b.lock().insert(
            (session.clone(), request.clone()),
            Pending {
                options: vec![PermissionOption {
                    id: styr_core::event::ANSWER_OPTION.into(),
                    kind: OptionKind::Other,
                    label: "Answer".into(),
                }],
                tx,
            },
        );
        assert!(matches!(
            b.resolve(&session, &request, "answer", "phone".into()),
            Err(ResolveError::BadOption(option)) if option == "answer"
        ));
        assert!(
            b.resolve(
                &session,
                &request,
                r#"answer:{"Which?":"A"}"#,
                "phone".into()
            )
            .is_ok()
        );
    }
}
