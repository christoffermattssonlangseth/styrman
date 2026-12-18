use super::{Daemon, Store};
use crate::api::Need;
use crate::policy::{Mode, Person, Role};
use crate::store::catch_up::{RESOLUTION_PAGE, ResolutionRef};
use anyhow::{Context, Result, ensure};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;
use styr_core::SessionStatus;
use styr_core::event::{
    ANSWER_OPTION, EventKind, OptionKind, PermissionOption, PermissionOutcome, Resolver,
    TimestampMs, ToolInfo, now_ms,
};
use styr_core::ids::{RequestId, SessionId};
use styr_core::phone::{
    CatchUpAnswer, CatchUpCounts, CatchUpExpiry, CatchUpItems, CatchUpWait, ServerMsg,
};
use tokio::sync::{Mutex, OwnedMutexGuard, oneshot};

const ITEM_LIMIT: usize = 20;
const RESOLUTION_BUDGET: usize = 8_192;

#[derive(Default)]
pub(super) struct LivePhone {
    sockets: usize,
    catch_up: Arc<Mutex<()>>,
}

pub(crate) struct CatchUpDelivery {
    pub since_ms: TimestampMs,
    pub message: Option<ServerMsg>,
    contributed: HashSet<SessionId>,
    waiting: Vec<(SessionId, Wait)>,
    actor: Option<(String, Role)>,
    mode: Mode,
    // Held until the socket has sent the frame and cleared the durable gap.
    _lease: OwnedMutexGuard<()>,
}

#[derive(Clone)]
struct Wait {
    request: RequestId,
    terminal: bool,
}

struct CatchUpRequest {
    db: PathBuf,
    device: String,
    since_ms: TimestampMs,
    until_ms: TimestampMs,
    visible: HashSet<SessionId>,
    waits: HashMap<SessionId, Vec<Wait>>,
}

impl Daemon {
    pub(crate) fn phone_connected(
        &self,
        device: &str,
        now: TimestampMs,
        min_gap: Duration,
    ) -> bool {
        let mut g = self.lock();
        let live = g.live.entry(device.to_owned()).or_default();
        live.sockets += 1;
        if live.sockets == 1
            && let Err(error) = g.store.begin_device_connection(
                device,
                now,
                i64::try_from(min_gap.as_millis()).unwrap_or(i64::MAX),
            )
        {
            tracing::warn!(%device, %error, "could not begin phone presence");
        }
        g.store
            .pending_device_gap(device)
            .is_ok_and(|since| since.is_some_and(|since| since <= now))
    }

    pub(crate) fn phone_disconnected(&self, device: &str) {
        let mut g = self.lock();
        if let Some(live) = g.live.get_mut(device) {
            live.sockets -= 1;
            if live.sockets == 0 {
                g.live.remove(device);
                record_presence(&g.store, device);
            }
        }
    }

    pub(crate) fn phone_seen(&self, device: &str) {
        let g = self.lock();
        if g.live.contains_key(device) {
            record_presence(&g.store, device);
        }
    }

    pub(crate) async fn phone_catch_up(
        self: Arc<Self>,
        device: String,
        until_ms: TimestampMs,
        mut visible: HashSet<SessionId>,
    ) -> Result<Option<CatchUpDelivery>> {
        let Some(gate) = self
            .lock()
            .live
            .get(&device)
            .map(|live| live.catch_up.clone())
        else {
            return Ok(None);
        };
        let lease = gate.lock_owned().await;
        let request = {
            let g = self.lock();
            let Some(since_ms) = g
                .store
                .pending_device_gap(&device)?
                .filter(|since| *since <= until_ms)
            else {
                return Ok(None);
            };
            let Some(db) = g.store.database_path() else {
                return Ok(None);
            };
            visible.retain(|id| g.shared_sessions.contains_key(id));
            let waits = visible
                .iter()
                .filter_map(|session| {
                    let tracker = g.trackers.get(session)?;
                    if tracker.status() != SessionStatus::NeedsApproval {
                        return None;
                    }
                    let requests = tracker
                        .open_requests()
                        .map(|request| Wait {
                            request: request.clone(),
                            terminal: false,
                        })
                        .chain(tracker.terminal_request().map(|request| Wait {
                            request: request.clone(),
                            terminal: true,
                        }))
                        .collect();
                    Some((session.clone(), requests))
                })
                .collect();
            CatchUpRequest {
                db,
                device,
                since_ms,
                until_ms,
                visible,
                waits,
            }
        };
        let (send, receive) = oneshot::channel();
        tokio::task::spawn_blocking(move || {
            let report = request.collect(lease, RESOLUTION_BUDGET, || send.is_closed());
            let _ = send.send(report);
        });
        Ok(Some(receive.await??))
    }

    /// Validate every contributing session, including those past the item cap.
    /// The socket calls this just before writing, without re-reading history.
    pub(crate) fn catch_up_is_current(
        &self,
        device: &str,
        delivery: &CatchUpDelivery,
        knows: impl Fn(&SessionId) -> bool,
    ) -> bool {
        let g = self.lock();
        let Ok((actor, mode)) = Self::check_phone_targets_in(&g, device, [(Need::Read, None)], "")
        else {
            return false;
        };
        mode == delivery.mode
            && actor_key(actor) == delivery.actor
            && delivery
                .contributed
                .iter()
                .all(|id| knows(id) && g.shared_sessions.contains_key(id))
            && delivery.waiting.iter().all(|(id, wait)| {
                g.trackers.get(id).is_some_and(|tracker| {
                    tracker.status() == SessionStatus::NeedsApproval
                        && if wait.terminal {
                            tracker.terminal_request() == Some(&wait.request)
                        } else {
                            tracker
                                .open_requests()
                                .any(|request| request == &wait.request)
                        }
                })
            })
    }

    pub(crate) fn finish_catch_up(&self, device: &str, since_ms: TimestampMs) {
        if let Err(error) = self.lock().store.finish_device_gap(device, since_ms) {
            tracing::warn!(%device, %error, "could not finish phone catch-up");
        }
    }
}

fn actor_key(actor: Option<Person>) -> Option<(String, Role)> {
    actor.map(|person| (person.id, person.role))
}

fn record_presence(store: &Store, device: &str) {
    if let Err(error) = store.record_device_connection(device, now_ms()) {
        tracing::warn!(%device, %error, "could not save last phone connection");
    }
}

impl CatchUpRequest {
    fn collect(
        self,
        lease: OwnedMutexGuard<()>,
        mut budget: usize,
        cancelled: impl Fn() -> bool,
    ) -> Result<CatchUpDelivery> {
        let store = Store::open_reader(&self.db)?;
        let actor = store
            .active_phone_person(&self.device)?
            .context("inactive catch-up device")?;
        let mode = store.team_mode()?;
        let mut items = CatchUpItems::default();
        let mut counts = CatchUpCounts::default();
        let mut contributed = HashSet::new();
        let mut cursor = None;
        let history_limited = loop {
            ensure!(!cancelled(), "catch-up socket closed");
            let limit = budget.min(RESOLUTION_PAGE);
            let page = store.catch_up_resolution_page(
                self.since_ms,
                self.until_ms,
                cursor.as_ref(),
                limit + 1,
            )?;
            let more = page.len() > limit;
            for entry in page.iter().take(limit) {
                if self.visible.contains(&entry.session) {
                    self.count_resolution(
                        &store,
                        entry,
                        &mut items,
                        &mut counts,
                        &mut contributed,
                    )?;
                }
            }
            budget -= limit;
            if !more || budget == 0 {
                break more;
            }
            cursor = page.into_iter().nth(limit - 1);
        };
        let mut waiting = Vec::new();
        for (session, requests) in &self.waits {
            ensure!(!cancelled(), "catch-up socket closed");
            if let Some((row, wait)) =
                self.oldest_wait(&store, mode, actor.as_ref(), session, requests)?
            {
                counts.waiting += 1;
                contributed.insert(session.clone());
                waiting.push((session.clone(), wait));
                let key = |row: &CatchUpWait| (row.since_ms, row.session.clone());
                let index = items
                    .waiting
                    .partition_point(|other| key(other) < key(&row));
                if index < ITEM_LIMIT {
                    items.waiting.insert(index, row);
                    items.waiting.truncate(ITEM_LIMIT);
                }
            }
        }
        let message = (counts != CatchUpCounts::default()).then_some(ServerMsg::CatchUp {
            since_ms: self.since_ms,
            until_ms: self.until_ms,
            items,
            counts,
            history_limited,
        });
        Ok(CatchUpDelivery {
            since_ms: self.since_ms,
            message,
            contributed,
            waiting,
            mode,
            actor: actor_key(actor),
            _lease: lease,
        })
    }

    fn count_resolution(
        &self,
        store: &Store,
        entry: &ResolutionRef,
        items: &mut CatchUpItems,
        counts: &mut CatchUpCounts,
        contributed: &mut HashSet<SessionId>,
    ) -> Result<()> {
        let Some(request) = entry.request.as_deref() else {
            return Ok(());
        };
        if entry.device.as_deref() == Some(self.device.as_str()) {
            return Ok(());
        }
        let answered = match entry.outcome.as_deref() {
            Some("selected" | "sent_unconfirmed") => true,
            // Older Claude adapters also called lifecycle cleanup "terminal".
            // A hook-sourced closure only answered the request if its tool ran.
            Some("cancelled") if entry.resolver.as_deref() == Some("terminal") => {
                entry.source != "hook" || store.catch_up_followed_by(entry, "tool_call")?
            }
            Some("cancelled" | "timed_out") => false,
            _ => return Ok(()),
        };
        let Some(request_seq) = store.first_resolution_request(entry, request)? else {
            return Ok(());
        };
        contributed.insert(entry.session.clone());
        if answered {
            counts.answered += 1;
            if items.answered.len() == ITEM_LIMIT {
                return Ok(());
            }
        } else {
            counts.expired += 1;
            if items.expired.len() == ITEM_LIMIT {
                return Ok(());
            }
        }
        let Some(EventKind::PermissionRequested { tool, options, .. }) =
            store.catch_up_event(&entry.session, request_seq)?
        else {
            return Ok(());
        };
        let title = tool_title(&tool);
        if answered {
            let Some(EventKind::PermissionResolved {
                request,
                outcome,
                by,
            }) = store.catch_up_event(&entry.session, entry.seq)?
            else {
                return Ok(());
            };
            let decision = match outcome {
                PermissionOutcome::Selected { option, kind } => {
                    decision_label(&tool, &options, &option, kind)
                }
                PermissionOutcome::SentUnconfirmed { .. } => "Sent (unconfirmed)".into(),
                _ => "Answered".into(),
            };
            let notice = if by == Resolver::Daemon && store.catch_up_followed_by(entry, "notice")? {
                store.catch_up_event(&entry.session, entry.seq + 1)?
            } else {
                None
            };
            items.answered.push(CatchUpAnswer {
                session: entry.session.clone(),
                request,
                title,
                decision,
                by: answer_source(store, by, notice.as_ref())?,
            });
        } else {
            let reason = if entry.outcome.as_deref() == Some("timed_out") {
                "Timed out"
            } else {
                "Cancelled"
            };
            items.expired.push(CatchUpExpiry {
                session: entry.session.clone(),
                request: request.into(),
                title,
                reason: reason.into(),
            });
        }
        Ok(())
    }

    fn oldest_wait(
        &self,
        store: &Store,
        mode: Mode,
        actor: Option<&Person>,
        session: &SessionId,
        requests: &[Wait],
    ) -> Result<Option<(CatchUpWait, Wait)>> {
        if mode == Mode::Team && actor.is_none_or(|actor| actor.role == Role::Viewer) {
            return Ok(None);
        }
        let mut oldest = None;
        let now = now_ms();
        let mut first = (TimestampMs::MAX, i64::MAX);
        for wait in requests {
            let Some((seq, at_ms, body)) = store.permission_row(session, &wait.request)? else {
                continue;
            };
            if (at_ms, seq) >= first {
                continue;
            }
            let Ok(EventKind::PermissionRequested {
                tool,
                options,
                expires_at_ms,
                ..
            }) = serde_json::from_str(&body)
            else {
                continue;
            };
            if (!wait.terminal && expires_at_ms.is_some_and(|expires| expires <= now))
                || (mode == Mode::Team
                    && actor.is_some_and(|actor| {
                        Daemon::authorize_permission(store, actor, session, &tool).is_err()
                    }))
            {
                continue;
            }
            first = (at_ms, seq);
            oldest = Some((
                CatchUpWait {
                    session: session.clone(),
                    title: tool_title(&tool),
                    since_ms: at_ms,
                    question: is_question(&tool, &options),
                    terminal: wait.terminal,
                },
                wait.clone(),
            ));
        }
        Ok(oldest)
    }
}

fn tool_title(tool: &ToolInfo) -> String {
    short_label(&tool.title)
        .or_else(|| short_label(&tool.name))
        .unwrap_or_else(|| "Request".into())
}

fn short_label(text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|line| !line.is_empty())?;
    let mut chars = line.chars();
    let mut label: String = chars.by_ref().take(160).collect();
    if chars.next().is_some() {
        label.push('…');
    }
    Some(label)
}

fn is_question(tool: &ToolInfo, options: &[PermissionOption]) -> bool {
    tool.name == "AskUserQuestion" && options.iter().any(|option| option.id == ANSWER_OPTION)
}

fn decision_label(
    tool: &ToolInfo,
    options: &[PermissionOption],
    option: &str,
    kind: OptionKind,
) -> String {
    if is_question(tool, options) && option.starts_with("answer:") {
        return "Answered".into();
    }
    match kind {
        OptionKind::AllowOnce | OptionKind::AllowAlways => "Allowed".into(),
        OptionKind::RejectOnce | OptionKind::RejectAlways => "Denied".into(),
        OptionKind::Other => options
            .iter()
            .find(|candidate| candidate.id == option)
            .and_then(|candidate| short_label(&candidate.label))
            .unwrap_or_else(|| "Answered".into()),
    }
}

fn answer_source(store: &Store, by: Resolver, next: Option<&EventKind>) -> Result<String> {
    Ok(match by {
        Resolver::Phone(id) if id.as_str().starts_with("slack:") => "Slack".into(),
        Resolver::Phone(id) => store
            .device(id.as_str())?
            .and_then(|device| short_label(&device.name))
            .unwrap_or_else(|| "Another device".into()),
        Resolver::Terminal => "Terminal".into(),
        Resolver::OtherClient => "Another client".into(),
        Resolver::Daemon => match next {
            Some(EventKind::Notice { text, .. }) if text.starts_with("Allowed by your rule:") => {
                "Learned rule"
            }
            Some(EventKind::Notice { text, .. })
                if text.starts_with("Allowed by workspace rule ")
                    || text.starts_with("Denied by workspace rule ") =>
            {
                "Workspace policy"
            }
            _ => "Styrman",
        }
        .into(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use styr_core::event::{EventSource, ToolKind};
    use styr_core::ids::{AgentKind, NativeSessionRef};
    use styr_core::ipc::SessionUpdate;

    #[test]
    fn catch_up_limits_historical_scan_and_marks_lower_bounds() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("store.sqlite");
        let mut store = Store::open(&db).unwrap();
        store.insert_device("phone", "Phone", &[0], 1).unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "test");
        let (session, _) = store
            .upsert_session(&SessionUpdate::for_native(native), 1)
            .unwrap();
        for (request, at_ms) in [("older", 2), ("newer", 3)] {
            store
                .append(
                    &session.id,
                    EventSource::Hook,
                    EventKind::PermissionRequested {
                        request: request.into(),
                        call: None,
                        reason: None,
                        options: vec![],
                        expires_at_ms: None,
                        tool: ToolInfo {
                            name: "test".into(),
                            title: "Test".into(),
                            kind: ToolKind::Other,
                            input: serde_json::Value::Null,
                            locations: vec![],
                        },
                    },
                    at_ms,
                )
                .unwrap();
            store
                .append(
                    &session.id,
                    EventSource::Daemon,
                    EventKind::PermissionResolved {
                        request: request.into(),
                        outcome: PermissionOutcome::Cancelled,
                        by: Resolver::Daemon,
                    },
                    at_ms,
                )
                .unwrap();
        }
        let lease = Arc::new(Mutex::new(())).try_lock_owned().unwrap();
        let result = CatchUpRequest {
            db,
            device: "phone".into(),
            since_ms: 1,
            until_ms: 4,
            visible: [session.id].into(),
            waits: HashMap::new(),
        }
        .collect(lease, 1, || false)
        .unwrap();
        let Some(ServerMsg::CatchUp {
            counts,
            items,
            history_limited,
            ..
        }) = &result.message
        else {
            panic!("expected catch-up");
        };
        assert!(*history_limited);
        assert_eq!(counts.expired, 1);
        assert_eq!(items.expired[0].request.as_str(), "newer");
    }
}
