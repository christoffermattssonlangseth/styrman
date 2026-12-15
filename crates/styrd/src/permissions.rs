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
use styr_core::event::{
    EventKind, EventSource, OptionKind, PermissionOption, PermissionOutcome, Resolver,
};
use styr_core::ids::{DeviceId, NativeSessionRef, RequestId, SessionId};
use styr_core::ipc::SessionUpdate;
use tokio::sync::oneshot;

#[derive(Debug)]
pub struct Answer {
    pub option: String,
    pub kind: OptionKind,
    pub device: DeviceId,
}

struct Pending {
    session: SessionId,
    options: Vec<PermissionOption>,
    tx: oneshot::Sender<Answer>,
}

#[derive(Default)]
pub struct Broker {
    pending: Mutex<HashMap<RequestId, Pending>>,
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

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<RequestId, Pending>> {
        self.pending.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Answer a pending request from the phone.
    pub fn resolve(
        &self,
        session: &SessionId,
        request: &RequestId,
        option: &str,
        device: DeviceId,
    ) -> Result<(), ResolveError> {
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
    }

    fn resolve_option(
        &self,
        session: &SessionId,
        request: &RequestId,
        option: &str,
        device: DeviceId,
        expected_kind: Option<OptionKind>,
    ) -> Result<(), ResolveError> {
        let mut map = self.lock();
        let p = map
            .get(request)
            .filter(|p| &p.session == session)
            .ok_or(ResolveError::NotPending)?;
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
        let p = map.remove(request).expect("present");
        p.tx.send(Answer {
            option: option.to_owned(),
            kind,
            device,
        })
        .map_err(|_| ResolveError::NotPending)
    }

    pub fn is_pending(&self, request: &RequestId) -> bool {
        self.lock().contains_key(request)
    }

    /// Whether a hook is waiting for the phone's answer in `session`.
    pub fn has_pending(&self, session: &SessionId) -> bool {
        self.lock().values().any(|p| &p.session == session)
    }
}

/// Records the resolution exactly once, including when the wait is cancelled.
struct Recorder {
    daemon: Arc<Daemon>,
    native: NativeSessionRef,
    request: RequestId,
    done: bool,
}

impl Recorder {
    fn record(&mut self, outcome: PermissionOutcome, by: Resolver) {
        if std::mem::replace(&mut self.done, true) {
            return;
        }
        self.daemon.broker.lock().remove(&self.request);
        // The adapter may already have closed it (e.g. PostToolUse arrived first).
        let still_open = self
            .daemon
            .session_view(&self.native)
            .map(|v| v.open_requests.contains(&self.request))
            .unwrap_or(true);
        if !still_open {
            return;
        }
        let ev = EventKind::PermissionResolved {
            request: self.request.clone(),
            outcome,
            by,
        };
        if let Err(e) = self.daemon.ingest(
            &SessionUpdate::for_native(self.native.clone()),
            EventSource::Daemon,
            vec![ev],
        ) {
            tracing::warn!("recording permission resolution failed: {e:#}");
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
        native: NativeSessionRef,
        request: RequestId,
        options: Vec<PermissionOption>,
        timeout: Duration,
    ) -> impl Future<Output = PermissionOutcome> + use<> {
        let (tx, rx) = oneshot::channel();
        self.broker.lock().insert(
            request.clone(),
            Pending {
                session,
                options,
                tx,
            },
        );
        let rec = Recorder {
            daemon: self.clone(),
            native,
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
                    rec.record(outcome.clone(), Resolver::Phone(a.device));
                    outcome
                }
                Ok(Err(_)) => {
                    rec.record(PermissionOutcome::Cancelled, Resolver::Daemon);
                    PermissionOutcome::Cancelled
                }
                Err(_) => {
                    rec.record(PermissionOutcome::TimedOut, Resolver::Daemon);
                    PermissionOutcome::TimedOut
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
            request.clone(),
            Pending {
                session: session.clone(),
                options: vec![PermissionOption {
                    id: styr_core::event::ANSWER_OPTION.into(),
                    kind: OptionKind::Other,
                    label: "Answer".into(),
                }],
                tx,
            },
        );
        assert_eq!(
            b.resolve(&session, &request, "answer", "phone".into()),
            Err(ResolveError::BadOption("answer".into()))
        );
        assert_eq!(
            b.resolve(
                &session,
                &request,
                r#"answer:{"Which?":"A"}"#,
                "phone".into()
            ),
            Ok(())
        );
    }
}
