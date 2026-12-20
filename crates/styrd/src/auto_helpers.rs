//! Share a new hook session when the kernel's process tree identifies its lead.

use super::Daemon;
use anyhow::{Result, ensure};
use styr_core::{
    event::{EventKind, EventSource, Origin, StartKind},
    ids::{NativeSessionRef, SessionId},
    ipc::SessionUpdate,
};

const AUTO_HELPERS: &str = "auto_helpers";

pub(super) fn can_auto_share(events: &[EventKind]) -> bool {
    !events.iter().any(|e| match e {
        EventKind::SessionStarted { start, .. } => *start != StartKind::New,
        EventKind::SessionEnded { .. } | EventKind::SharingChanged { shared: false } => true,
        _ => false,
    })
}

impl Daemon {
    pub(super) fn auto_helpers_config(
        &self,
        enabled: Option<bool>,
        peer_pid: Option<u32>,
    ) -> Result<bool> {
        if let Some(enabled) = enabled {
            ensure!(
                self.caller_is_owner(peer_pid),
                "change auto-helpers from your own terminal"
            );
            self.lock()
                .store
                .set_meta(AUTO_HELPERS, if enabled { "on" } else { "off" })?;
        }
        Ok(self.lock().store.meta(AUTO_HELPERS)?.as_deref() != Some("off"))
    }

    pub(super) fn direct_hook_lead(
        &self,
        peer_pid: Option<u32>,
        native: &NativeSessionRef,
        agent_pid: Option<u32>,
    ) -> Result<Option<(u32, SessionId)>> {
        let Some(peer_pid) = peer_pid else {
            return Ok(None);
        };
        let known = self.session_by_native(native)?;
        if known.as_ref().is_some_and(|r| r.launch_id.is_some()) {
            return Ok(None);
        }
        let agent_pid = agent_pid.or_else(|| known.and_then(|r| r.agent_pid));
        self.hook_lead(peer_pid, native, agent_pid)
    }

    pub(super) fn share_direct_helper(
        &self,
        update: &SessionUpdate,
        lead: &SessionId,
    ) -> Result<bool> {
        let Some(native) = &update.native else {
            return Ok(false);
        };
        let g = self.lock();
        if let Some(rec) = g.store.session_by_native(native)? {
            if rec.shared {
                return Ok(true);
            }
            if &rec.id == lead
                || rec.launch_id.is_some()
                || rec.last_seq != 0
                || g.trackers.contains_key(&rec.id)
                || g.store
                    .meta(&format!("{}{id}", crate::peers::HELPER_OF_KEY, id = rec.id))?
                    .is_some()
            {
                return Ok(false);
            }
        }
        if g.store.meta(AUTO_HELPERS)?.as_deref() == Some("off")
            || !g.store.session(lead)?.is_some_and(|r| r.shared)
            || g.trackers
                .get(lead)
                .is_some_and(|t| t.status() == styr_core::SessionStatus::Done)
        {
            return Ok(false);
        }
        // The helper inherits the lead's person. Its workspace policies still
        // come from the helper's own folders, just as on an explicit launch.
        let owner = g.store.session_started_by(lead)?;
        self.ingest_current(
            g,
            update,
            EventSource::Daemon,
            vec![EventKind::SharingChanged { shared: true }],
            super::IngestOptions {
                auto_helper: Some((lead, owner.as_deref())),
                ..Default::default()
            },
        )?;
        Ok(true)
    }

    pub(super) fn attribute_direct_prompt(
        &self,
        session: &SessionId,
        lead: &SessionId,
        events: &mut [EventKind],
    ) -> Result<()> {
        let Some(origin) = events.iter_mut().find_map(|e| match e {
            EventKind::UserMessage {
                origin: origin @ Origin::Terminal,
                ..
            } => Some(origin),
            _ => None,
        }) else {
            return Ok(());
        };
        if self.started_by_agent(session).as_ref() == Some(lead)
            && self.lock().store.first_user_prompt(session)?.is_none()
        {
            *origin = Origin::Remote(
                format!("{}{lead}", crate::peers::AGENT_DEVICE_PREFIX)
                    .as_str()
                    .into(),
            );
        }
        Ok(())
    }

    pub(super) fn ingest_hook_report(
        &self,
        mut update: SessionUpdate,
        source: EventSource,
        mut events: Vec<EventKind>,
        peer_pid: Option<u32>,
    ) -> Result<(SessionId, Vec<u64>)> {
        if source == EventSource::Hook
            && can_auto_share(&events)
            && let Some(native) = &update.native
            && let Some((pid, lead)) = self.direct_hook_lead(peer_pid, native, update.agent_pid)?
        {
            update.agent_pid = Some(pid);
            update.launch_id = None;
            if self.share_direct_helper(&update, &lead)?
                && let Some(rec) = self.session_by_native(native)?
            {
                self.attribute_direct_prompt(&rec.id, &lead, &mut events)?;
            }
        }
        self.ingest(&update, source, events)
    }
}
