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
use styr_core::event::{OptionKind, PermissionOption, PermissionOutcome, Resolver};
use styr_core::ids::{DeviceId, RequestId, SessionId};
use tokio::sync::oneshot;

struct Answer {
    option: String,
    kind: OptionKind,
    device: DeviceId,
    committed: oneshot::Sender<bool>,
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
        self.resolve_with_receipt(session, request, option, device)
            .map(drop)
    }

    /// Offer a phone answer and return a receipt for its durable resolution.
    pub(crate) fn resolve_with_receipt(
        &self,
        session: &SessionId,
        request: &RequestId,
        option: &str,
        device: DeviceId,
    ) -> Result<oneshot::Receiver<bool>, ResolveError> {
        self.resolve_option(session, request, option, device, None)
    }

    /// Slack may only select a one-time option, checked against the live waiter.
    pub(crate) fn resolve_once(
        &self,
        session: &SessionId,
        request: &RequestId,
        option: &PermissionOption,
        device: DeviceId,
    ) -> Result<(), ResolveError> {
        if !matches!(option.kind, OptionKind::AllowOnce | OptionKind::RejectOnce) {
            return Err(ResolveError::BadOption(option.id.clone()));
        }
        self.resolve_option(session, request, &option.id, device, Some(option.kind))
            .map(drop)
    }

    fn resolve_option(
        &self,
        session: &SessionId,
        request: &RequestId,
        option: &str,
        device: DeviceId,
        expected_kind: Option<OptionKind>,
    ) -> Result<oneshot::Receiver<bool>, ResolveError> {
        let mut map = self.lock();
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
            device,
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
    fn record(&mut self, outcome: PermissionOutcome, by: Resolver) -> bool {
        if std::mem::replace(&mut self.done, true) {
            return false;
        }
        let result = self
            .daemon
            .persist_hook_resolution(&self.session, &self.request, outcome, by);
        self.daemon.broker.close(&self.session, &self.request);
        match result {
            Ok(committed) => committed,
            Err(error) => {
                tracing::warn!(%error, "recording permission resolution failed");
                false
            }
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // The hook went away before an answer: the user dealt with it in the terminal.
        if !self.daemon.broker.stopping.load(Ordering::Acquire) {
            self.record(PermissionOutcome::Cancelled, Resolver::Terminal);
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
            match tokio::time::timeout(timeout, rx).await {
                Ok(Ok(a)) => {
                    let outcome = PermissionOutcome::Selected {
                        option: a.option,
                        kind: a.kind,
                    };
                    let committed = rec.record(outcome.clone(), Resolver::Phone(a.device));
                    let _ = a.committed.send(committed);
                    if committed {
                        outcome
                    } else {
                        PermissionOutcome::Cancelled
                    }
                }
                Ok(Err(_)) => {
                    rec.record(PermissionOutcome::Cancelled, Resolver::Daemon);
                    PermissionOutcome::Cancelled
                }
                Err(_) => {
                    if rec.record(PermissionOutcome::TimedOut, Resolver::Daemon) {
                        PermissionOutcome::TimedOut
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
