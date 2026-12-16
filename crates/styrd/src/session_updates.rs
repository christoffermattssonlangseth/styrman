//! Shared inputs for phone list updates. The socket still applies its own policy
//! and checkout activity before sending anything.

use super::{BusMsg, Daemon};
use crate::daemon::checkouts::CheckoutInput;
use crate::store::SessionRecord;
use anyhow::Result;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;
use styr_core::SessionStatus;
use styr_core::ids::SessionId;
use styr_core::ipc::SessionSummary;
use tokio::runtime::Handle;
use tokio::sync::broadcast;

const WINDOW: Duration = Duration::from_millis(150);

type Validity = Arc<AtomicBool>;

pub(super) struct SharedSession {
    pub(super) visible: Validity,
    pub(super) ordinary: Validity,
}

impl Default for SharedSession {
    fn default() -> Self {
        Self {
            visible: Arc::new(AtomicBool::new(true)),
            ordinary: Arc::new(AtomicBool::new(true)),
        }
    }
}

impl SharedSession {
    pub(super) fn transition(&mut self) {
        self.ordinary.store(false, Ordering::Release);
        self.ordinary = Arc::new(AtomicBool::new(true));
    }
}

impl Drop for SharedSession {
    fn drop(&mut self) {
        self.visible.store(false, Ordering::Release);
        self.ordinary.store(false, Ordering::Release);
    }
}

/// The fields committed by an urgent ingest, even if the socket processes it
/// after the next turn or permission transition.
#[derive(Debug)]
pub(super) struct SessionSeed {
    pub(super) record: SessionRecord,
    pub(super) status: SessionStatus,
    pub(super) activity: Option<String>,
}

#[derive(Debug)]
pub(crate) struct PhoneSummary {
    pub(crate) summary: SessionSummary,
    pub(crate) checkout: Option<CheckoutInput>,
    pub(super) visible: Validity,
}

impl PhoneSummary {
    pub(crate) fn is_visible(&self) -> bool {
        self.visible.load(Ordering::Acquire)
    }
}

#[derive(Debug)]
pub struct SessionChange {
    pub(crate) id: SessionId,
    pub(crate) forgotten: bool,
    validity: Option<Validity>,
    seed: Option<Box<SessionSeed>>,
    summary: OnceLock<Result<Option<PhoneSummary>>>,
    // A changed checkout input can also update other waiting sessions. Share
    // their base summaries among the sockets affected by this change.
    waiting: Mutex<HashMap<SessionId, Option<Arc<PhoneSummary>>>>,
}

impl SessionChange {
    fn new(
        id: SessionId,
        validity: Option<Validity>,
        seed: Option<Box<SessionSeed>>,
        forgotten: bool,
    ) -> Arc<Self> {
        Arc::new(Self {
            id,
            forgotten,
            validity,
            seed,
            summary: OnceLock::new(),
            waiting: Mutex::new(HashMap::new()),
        })
    }

    pub(crate) fn is_removal(&self) -> bool {
        self.validity.is_none()
    }

    pub(crate) fn is_valid(&self) -> bool {
        self.validity
            .as_ref()
            .is_none_or(|valid| valid.load(Ordering::Acquire))
    }

    pub(crate) fn summary(&self, daemon: &Daemon) -> Result<Option<&PhoneSummary>> {
        self.summary
            .get_or_init(|| daemon.phone_summary(&self.id, self.seed.as_deref()))
            .as_ref()
            .map(Option::as_ref)
            .map_err(|error| anyhow::anyhow!("{error:#}"))
    }

    pub(crate) fn waiting_summary(
        &self,
        daemon: &Daemon,
        id: &SessionId,
    ) -> Result<Option<Arc<PhoneSummary>>> {
        let mut waiting = self.waiting.lock().unwrap_or_else(|p| p.into_inner());
        if !waiting.contains_key(id) {
            waiting.insert(id.clone(), daemon.phone_summary(id, None)?.map(Arc::new));
        }
        Ok(waiting[id]
            .as_ref()
            .filter(|s| s.is_visible() && s.summary.status == SessionStatus::Waiting)
            .cloned())
    }
}

pub(super) struct SessionChanges {
    bus: broadcast::Sender<BusMsg>,
    runtime: Option<Handle>,
    pending: Arc<Mutex<HashMap<SessionId, Validity>>>,
}

impl SessionChanges {
    pub(super) fn new(bus: broadcast::Sender<BusMsg>) -> Self {
        Self {
            bus,
            runtime: Handle::try_current().ok(),
            pending: Default::default(),
        }
    }

    pub(super) fn ordinary(&self, id: &SessionId, valid: Validity) {
        if self.bus.receiver_count() == 0 || !valid.load(Ordering::Acquire) {
            return;
        }
        let Some(runtime) = self.runtime.clone().or_else(|| Handle::try_current().ok()) else {
            self.immediate(id, valid, None);
            return;
        };
        let mut pending = self.pending.lock().unwrap_or_else(|p| p.into_inner());
        if pending
            .get(id)
            .is_some_and(|prior| Arc::ptr_eq(prior, &valid))
        {
            return;
        }
        pending.insert(id.clone(), valid.clone());
        let deadline = tokio::time::Instant::now() + WINDOW;
        let (pending, bus, id) = (self.pending.clone(), self.bus.clone(), id.clone());
        runtime.spawn(async move {
            tokio::time::sleep_until(deadline).await;
            let mut pending = pending.lock().unwrap_or_else(|p| p.into_inner());
            if !pending
                .get(&id)
                .is_some_and(|current| Arc::ptr_eq(current, &valid))
            {
                return;
            }
            pending.remove(&id);
            if valid.load(Ordering::Acquire) {
                let _ = bus.send(BusMsg::SessionChanged(SessionChange::new(
                    id,
                    Some(valid),
                    None,
                    false,
                )));
            }
        });
    }

    pub(super) fn immediate(
        &self,
        id: &SessionId,
        valid: Validity,
        seed: Option<Box<SessionSeed>>,
    ) {
        let _ = self.bus.send(BusMsg::SessionChanged(SessionChange::new(
            id.clone(),
            Some(valid),
            seed,
            false,
        )));
    }

    pub(super) fn remove(&self, id: &SessionId, forgotten: bool) {
        let _ = self.bus.send(BusMsg::SessionChanged(SessionChange::new(
            id.clone(),
            None,
            None,
            forgotten,
        )));
    }
}
