use super::{Daemon, Store};
use crate::api::Need;
use crate::policy::{Mode, Person, Role};
use crate::store::catch_up::{Gap, PendingGap, RESOLUTION_PAGE, ResolutionRef};
use anyhow::{Context, Result, ensure};
use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::Arc;
use styr_core::SessionStatus;
use styr_core::event::{
    ANSWER_OPTION, EventKind, OptionKind, PermissionDecisionKind, PermissionOption,
    PermissionOutcome, Resolver, TimestampMs, ToolInfo, now_ms,
};
use styr_core::ids::{RequestId, SessionId};
use styr_core::phone::{
    CatchUpAnswer, CatchUpCounts, CatchUpExpiry, CatchUpItems, CatchUpWait, ServerMsg,
};
use tokio::sync::{OwnedMutexGuard, oneshot};

const ITEM_LIMIT: usize = 20;
const RESOLUTION_BUDGET: usize = 8_192;

pub(crate) struct CatchUpDelivery {
    gap: Gap,
    delivered_through: i64,
    pub message: Option<ServerMsg>,
    history_limited: bool,
    contributed: HashSet<SessionId>,
    waiting: Vec<(SessionId, Wait)>,
    actor: Option<(String, Role)>,
    mode: Mode,
    // Held until the socket has sent the frame and cleared the durable gap.
    lease: OwnedMutexGuard<()>,
}

impl CatchUpDelivery {
    pub(crate) fn empty_message(&self) -> ServerMsg {
        ServerMsg::CatchUp {
            since_ms: self.gap.since_ms(),
            until_ms: self.gap.end.at_ms,
            items: CatchUpItems::default(),
            counts: CatchUpCounts::default(),
            history_limited: self.history_limited,
        }
    }

    /// A limited scan with no eligible items has not established an empty gap.
    pub(crate) fn finish(self, daemon: &Daemon, device: &str) {
        if self.message.is_some() || !self.history_limited {
            daemon
                .phone_presence
                .finish(device, self.delivered_through, self.lease);
        }
    }
}

#[derive(Clone)]
struct Wait {
    request: RequestId,
    terminal: bool,
}

struct CatchUpRequest {
    db: PathBuf,
    device: String,
    gaps: Vec<PendingGap>,
    visible: HashSet<SessionId>,
    waits: HashMap<SessionId, Vec<Wait>>,
}

impl Daemon {
    pub(crate) async fn phone_catch_up(
        self: Arc<Self>,
        device: String,
        mut visible: HashSet<SessionId>,
    ) -> Result<Option<CatchUpDelivery>> {
        let Some(gate) = self.phone_presence.delivery_gate(&device) else {
            return Ok(None);
        };
        let lease = gate.lock_owned().await;
        let gaps = self.phone_presence.pending_gaps(&device).await;
        if gaps.is_empty() {
            return Ok(None);
        }
        let request = {
            let g = self.lock();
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
                gaps,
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
}

fn actor_key(actor: Option<Person>) -> Option<(String, Role)> {
    actor.map(|person| (person.id, person.role))
}

impl CatchUpRequest {
    fn collect(
        self,
        lease: OwnedMutexGuard<()>,
        budget_per_gap: usize,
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
        let last = self.gaps.last().context("missing catch-up gap")?;
        let gap = Gap {
            start: self.gaps[0].gap.start,
            end: last.gap.end,
        };
        let mut history_limited = false;
        let mut counted = HashSet::new();
        // Count only absence intervals. Visit the newest first so the item cap
        // still favors recent resolutions when several gaps need one report.
        for pending in self.gaps.iter().rev() {
            let mut budget = budget_per_gap;
            let mut cursor = None;
            while budget > 0 {
                ensure!(!cancelled(), "catch-up socket closed");
                let limit = budget.min(RESOLUTION_PAGE);
                let page =
                    store.catch_up_resolution_page(pending.gap, cursor.as_ref(), limit + 1)?;
                let more = page.len() > limit;
                for entry in page.iter().take(limit) {
                    if self.visible.contains(&entry.session) {
                        self.count_resolution(
                            &store,
                            entry,
                            &mut items,
                            &mut counts,
                            &mut contributed,
                            &mut counted,
                        )?;
                    }
                }
                budget -= page.len().min(limit);
                if !more {
                    break;
                }
                if budget == 0 {
                    history_limited = true;
                    break;
                }
                cursor = page.into_iter().nth(limit - 1);
            }
        }
        let mut waiting = Vec::new();
        for (session, requests) in &self.waits {
            ensure!(!cancelled(), "catch-up socket closed");
            if let Some((row, wait)) =
                self.oldest_wait(&store, mode, actor.as_ref(), session, requests, gap.end)?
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
            since_ms: gap.since_ms(),
            until_ms: gap.end.at_ms,
            items,
            counts,
            history_limited,
        });
        Ok(CatchUpDelivery {
            gap,
            delivered_through: last.id,
            message,
            history_limited,
            contributed,
            waiting,
            mode,
            actor: actor_key(actor),
            lease,
        })
    }

    fn count_resolution(
        &self,
        store: &Store,
        entry: &ResolutionRef,
        items: &mut CatchUpItems,
        counts: &mut CatchUpCounts,
        contributed: &mut HashSet<SessionId>,
        counted: &mut HashSet<(SessionId, i64)>,
    ) -> Result<()> {
        let Some(request) = entry.request.as_deref() else {
            return Ok(());
        };
        // A corrected card reads as its correction, even one that committed
        // after the gap closed. The request is counted once.
        let correction = if entry.outcome.as_deref() == Some("cancelled") {
            match store.first_resolution_request(entry, request)? {
                Some(seq) => store.resolution_correction(entry, request, seq)?,
                None => None,
            }
        } else {
            None
        };
        let entry = correction.as_ref().unwrap_or(entry);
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
        if !counted.insert((entry.session.clone(), request_seq)) {
            return Ok(());
        }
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
                decided_by,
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
            let source = decided_by.filter(|_| by == Resolver::Daemon);
            let notice = if source.is_none()
                && by == Resolver::Daemon
                && store.catch_up_followed_by(entry, "notice")?
            {
                store.catch_up_event(&entry.session, entry.seq + 1)?
            } else {
                None
            };
            items.answered.push(CatchUpAnswer {
                session: entry.session.clone(),
                request,
                title,
                decision,
                by: if let Some(decision) = source {
                    match decision.kind {
                        PermissionDecisionKind::WorkspaceRule => "Workspace policy",
                        PermissionDecisionKind::LearnedApproval => "Learned rule",
                        PermissionDecisionKind::NightGuard => "Night guard",
                        PermissionDecisionKind::NightPlan => "Night plan",
                        PermissionDecisionKind::GoalPermit => "Goal permit",
                        PermissionDecisionKind::SavedAnswer => "Saved answer",
                        PermissionDecisionKind::LeadAnswer => "Kapten",
                        PermissionDecisionKind::PolicyMode | PermissionDecisionKind::Unknown => {
                            "Styrman"
                        }
                    }
                    .into()
                } else {
                    answer_source(store, by, notice.as_ref())?
                },
            });
        } else {
            let reason = match (
                entry.outcome.as_deref(),
                entry.resolver.as_deref(),
                entry.source.as_str(),
            ) {
                (Some("timed_out"), _, _) => "Timed out",
                // Menu dispatch failures close the PTY request on behalf of the daemon.
                (Some("cancelled"), Some("daemon"), "pty") => "Terminal answer failed",
                _ => "Cancelled",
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
        end: crate::store::catch_up::PresenceStamp,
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
            if (at_ms, seq) >= first || !store.request_before_gap_end(session, seq, at_ms, end)? {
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
    use crate::store::catch_up::PresenceStamp;
    use styr_core::event::{EventSource, ToolKind};
    use styr_core::ids::{AgentKind, NativeSessionRef};
    use styr_core::ipc::SessionUpdate;
    use tokio::sync::Mutex;

    #[tokio::test]
    async fn catch_up_limits_counts_and_only_clears_an_empty_gap_after_a_complete_scan() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("store.sqlite");
        let mut store = Store::open(&db).unwrap();
        store.insert_device("phone", "Phone", &[0], 1).unwrap();
        let native = NativeSessionRef::new(AgentKind::Claude, "test");
        let (session, _) = store
            .upsert_session(&SessionUpdate::for_native(native), 1)
            .unwrap();
        let hidden = NativeSessionRef::new(AgentKind::Claude, "hidden");
        let (hidden, _) = store
            .upsert_session(&SessionUpdate::for_native(hidden), 1)
            .unwrap();
        for (id, request, at_ms) in [
            (&session.id, "older", 2),
            (&session.id, "newer", 3),
            (&hidden.id, "hidden", 4),
        ] {
            store
                .append(
                    id,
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
                        decided_by: None,
                        command_comparison: None,
                    },
                    at_ms,
                )
                .unwrap();
            store
                .append(
                    id,
                    EventSource::Daemon,
                    EventKind::PermissionResolved {
                        request: request.into(),
                        outcome: PermissionOutcome::Cancelled,
                        by: Resolver::Daemon,
                        decided_by: None,
                    },
                    at_ms,
                )
                .unwrap();
        }
        let stamp = |at_ms| PresenceStamp {
            at_ms,
            cursor: None,
        };
        let collect = |until_ms, visible, budget| {
            let lease = Arc::new(Mutex::new(())).try_lock_owned().unwrap();
            CatchUpRequest {
                db: db.clone(),
                device: "phone".into(),
                gaps: vec![PendingGap {
                    id: 1,
                    gap: Gap {
                        start: stamp(1),
                        end: stamp(until_ms),
                    },
                }],
                visible,
                waits: HashMap::new(),
            }
            .collect(lease, budget, || false)
            .unwrap()
        };
        let result = collect(3, [session.id.clone()].into(), 1);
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

        store
            .begin_device_connection("phone", stamp(1), Some(1), None)
            .unwrap();
        store
            .begin_device_connection("phone", stamp(4), Some(1), None)
            .unwrap();
        let daemon = Daemon::open(store, vec![]).unwrap();
        let limited = collect(4, [session.id].into(), 1);
        assert!(limited.history_limited && limited.message.is_none());
        limited.finish(&daemon, "phone");
        assert_eq!(
            daemon.phone_presence.pending_gaps("phone").await[0].gap,
            Gap {
                start: stamp(1),
                end: stamp(4)
            }
        );
        let complete = collect(4, HashSet::new(), 3);
        assert!(!complete.history_limited && complete.message.is_none());
        complete.finish(&daemon, "phone");
        assert!(daemon.phone_presence.pending_gaps("phone").await.is_empty());
    }

    #[test]
    fn a_late_terminal_confirmation_replaces_the_cancelled_card() {
        let home = tempfile::tempdir().unwrap();
        let db = home.path().join("store.sqlite");
        let mut store = Store::open(&db).unwrap();
        store.insert_device("phone", "Phone", &[0], 1).unwrap();
        let native = NativeSessionRef::new(AgentKind::Codex, "late");
        let (session, _) = store
            .upsert_session(&SessionUpdate::for_native(native), 1)
            .unwrap();
        let resolved = |outcome, by| EventKind::PermissionResolved {
            request: "r".into(),
            outcome,
            by,
            decided_by: None,
        };
        for kind in [
            EventKind::PermissionRequested {
                request: "r".into(),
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
                decided_by: None,
                command_comparison: None,
            },
            resolved(PermissionOutcome::Cancelled, Resolver::Terminal),
            resolved(
                PermissionOutcome::Selected {
                    option: "opt-0".into(),
                    kind: styr_core::event::OptionKind::AllowOnce,
                },
                Resolver::Phone("watch".into()),
            ),
        ] {
            store
                .append(&session.id, EventSource::Pty, kind, 2)
                .unwrap();
        }
        // The request, its cancellation and the answer are cursors 1, 2 and 3.
        let stamp = |cursor| PresenceStamp {
            at_ms: 1,
            cursor: Some(cursor),
        };
        let gap = |id, start, end| PendingGap {
            id,
            gap: Gap {
                start: stamp(start),
                end: stamp(end),
            },
        };
        for gaps in [
            // The answer committed after the gap closed.
            vec![gap(1, 0, 2)],
            vec![gap(1, 0, 3)],
            // The cancellation in one gap, the answer in the next.
            vec![gap(1, 0, 2), gap(2, 2, 3)],
        ] {
            let lease = Arc::new(Mutex::new(())).try_lock_owned().unwrap();
            let result = CatchUpRequest {
                db: db.clone(),
                device: "phone".into(),
                gaps,
                visible: [session.id.clone()].into(),
                waits: HashMap::new(),
            }
            .collect(lease, 10, || false)
            .unwrap();
            let Some(ServerMsg::CatchUp { counts, items, .. }) = &result.message else {
                panic!("expected catch-up");
            };
            assert_eq!((counts.answered, counts.expired), (1, 0));
            assert_eq!(items.answered.len(), 1);
            assert_ne!(items.answered[0].decision, "Answered");
        }
    }
}
